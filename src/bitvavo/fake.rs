//! A stateful stand-in for Bitvavo's REST API v2 and its account WebSocket, for tests. It keeps
//! orders and trades, checks the four authentication headers of every private request the way
//! Bitvavo does (key, timestamp inside the window, HMAC-SHA256 signature), honours the requests
//! this crate makes and replies in the shapes of Bitvavo's published OpenAPI description and
//! WebSocket reference. Behaviour switches let a test model the failures that matter: an order
//! accepted whose reply is lost, a refusal, a rate limit, a revoked key, a stop of the stream.
//!
//! The shapes are **constructed from the documentation, not captured from a funded account**:
//! no key for Bitvavo exists in this project. What was observed against the live service without
//! a key is the public endpoints (`/time`, `/markets`, `/ticker/*`) and the form of its errors
//! (`{"errorCode": 305, "error": "..."}`), which the fake repeats.
//!
//! A cancel changes the order at once but pushes nothing down the stream, so that a test sees
//! the order as the adapter reads it (the runtime reads it again a moment after a cancel); a test
//! that wants the stream's `canceled` event pushes it with [`BitvavoExchange::change_order`].

use std::collections::{HashMap, VecDeque};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use ring::hmac;
use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::connection::account_fingerprint;
use super::{FIELD_API_KEY, FIELD_API_SECRET};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "fake-bitvavo-api-key-0123456789abcdef0123456789abcdef0123456789abcdef";
pub const API_SECRET: &str =
    "fake-bitvavo-api-secret-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// The market every scenario trades in: a price of 50000 and a tick of 1.
pub const MARKET: &str = "BTC-EUR";
/// A second market that trades.
pub const OTHER_MARKET: &str = "ETH-EUR";
/// A market that is halted.
pub const HALTED_MARKET: &str = "OLD-EUR";
pub const PRICE: &str = "50000";
/// Bitvavo's window for a request, as the fake enforces it.
const WINDOW_MS: i64 = 10_000;
const DAY_MS: i64 = 86_400_000;

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_API_SECRET, API_SECRET)
}

/// The account the fake's key names, as the connection reports it.
pub fn account_id() -> String {
    account_fingerprint(API_KEY)
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: String,
    pub client_id: String,
    pub market: String,
    pub side: String,
    pub kind: String,
    pub tif: String,
    pub amount: Option<String>,
    pub amount_quote: Option<String>,
    pub price: Option<String>,
    pub trigger: Option<String>,
    pub post_only: bool,
    /// Bitvavo's own words: `new`, `partiallyFilled`, `filled`, `canceled`, `expired`.
    pub status: String,
    pub filled: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug)]
pub struct FakeTrade {
    pub id: String,
    pub order_id: String,
    pub market: String,
    /// The taker's side, as Bitvavo's list says it.
    pub side: String,
    pub amount: String,
    pub price: String,
    pub time_ms: i64,
}

#[derive(Default)]
pub struct State {
    pub orders: Vec<FakeOrder>,
    pub trades: Vec<FakeTrade>,
    next_id: u64,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the balance would be.
    pub refuse_create: bool,
    /// Answer the next N requests with 429.
    pub rate_limit_next: usize,
    /// How long after the request the 429 says the allowance returns (`bitvavo-ratelimit-resetat`),
    /// in milliseconds.
    pub rate_limit_reset_in_ms: i64,
    /// Answer an update or a cancel of an order that is not active with code 233 ("Order must be
    /// active ...", as ccxt reports) and status 400, instead of 240 and 404.
    pub not_active_is_233: bool,
    /// Say the time only in the text ("The ban expires at <ms>."), as Bitvavo words a 105, and
    /// leave the header out.
    pub rate_limit_time_in_text_only: bool,
    /// Orders whose client id a list shows as a number, so that it cannot be read.
    pub unreadable_client_ids: Vec<String>,
    /// A list's `end` leaves out the row at exactly that time (Bitvavo's documents do not say
    /// whether it is included, so the adapter must not depend on it either way).
    pub end_exclusive: bool,
    /// The market of every `GET /trades`, in the order asked.
    pub trade_markets: Vec<String>,
    /// Answer a lookup of one order by client id (`GET /order?clientOrderId=`) with 240, "no such
    /// order", for an order that is no longer open: the code is documented as "does not exist or
    /// is no longer active", so this is what a finished order may be told.
    pub direct_lookup_open_only: bool,
    /// Answer the next N private requests as Bitvavo does one stamped outside its window (403,
    /// code 304), doing nothing.
    pub late_next: usize,
    /// Answer every private request as a revoked key would.
    pub revoked: bool,
    /// Refuse a request whose timestamp is outside its window of the real time (Bitvavo does;
    /// the conformance suite moves a manual clock by minutes, which no real clock does, so
    /// only the tests of the timestamp turn it on).
    pub enforce_window: bool,
    /// A key that may view but not trade: the orders and trades are refused with code 310.
    pub view_only: bool,
    /// Create the next order, then answer it with this HTTP status instead of success.
    pub status_after_create: Option<u16>,
    /// Answer the next order write with this status, doing nothing.
    pub status_for_next_write: Option<u16>,
    /// Answer an update with another order's id, as if the order had been replaced.
    pub new_id_on_update: bool,
    /// Every request, as `METHOD path` (no query).
    pub requests_seen: Vec<String>,
    /// Every `POST /v2/order` body.
    pub order_bodies: Vec<Value>,
    /// Every `PUT /v2/order` body.
    pub update_bodies: Vec<Value>,
    /// Every `DELETE /v2/order` query.
    pub cancel_queries: Vec<String>,
    /// Public requests that carried a key header (there must be none).
    pub keyed_public_requests: usize,
    /// Private requests refused for their signature, key or time.
    pub refused_signatures: usize,
    /// The widest window of trades a request asked for, in milliseconds.
    pub widest_trade_window_ms: i64,
    /// Orders (by id) sent in a form that cannot be read, as an odd row would be.
    pub unreadable: Vec<String>,
    /// Where the exchange announces every change of an order it makes itself (a new order, a
    /// cancel, an update), as Bitvavo does; `None` leaves the announcing to the test.
    pub announce: Option<Pusher>,
}

/// Sends an `order` event to every open stream connection.
pub type Pusher = Arc<dyn Fn(&Value) + Send + Sync>;

fn announce(state: &State, order: &FakeOrder) {
    if let Some(push) = &state.announce {
        push(&order_json(order));
    }
}

pub struct FakeBitvavo {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn is_working(status: &str) -> bool {
    matches!(status, "new" | "partiallyFilled" | "awaitingTrigger")
}

fn dec(text: &str) -> Decimal {
    text.parse().unwrap_or_default()
}

fn order_json(order: &FakeOrder) -> Value {
    let filled = dec(&order.filled);
    let price = order.price.as_deref().map_or_else(|| dec(PRICE), dec);
    let amount = order.amount.as_deref().map(dec);
    let quote_done = filled * price;
    let fee = quote_done * dec("0.0025");
    let mut value = json!({
        "orderId": order.id, "clientOrderId": order.client_id, "market": order.market,
        "created": order.created_ms, "updated": order.updated_ms, "status": order.status,
        "side": order.side, "orderType": order.kind,
        "filledAmount": order.filled, "filledAmountQuote": quote_done.to_string(),
        "feePaid": fee.round_dp(2).to_string(), "feeCurrency": "EUR", "fills": [],
        "selfTradePrevention": "cancelNewest", "visible": is_working(&order.status),
        "timeInForce": order.tif, "postOnly": order.post_only, "operatorId": 1,
        "onHold": "0", "onHoldCurrency": "EUR"
    });
    if let Some(amount) = amount {
        value["amount"] = json!(order.amount);
        value["amountRemaining"] = json!((amount - filled).max(Decimal::ZERO).to_string());
    }
    if let Some(quote) = &order.amount_quote {
        value["amountQuote"] = json!(quote);
    }
    if let Some(price) = &order.price {
        value["price"] = json!(price);
    }
    if let Some(trigger) = &order.trigger {
        value["triggerAmount"] = json!(trigger);
        value["triggerType"] = json!("price");
        value["triggerReference"] = json!("lastTrade");
    }
    value
}

/// The order as a list shows it: unreadable when the test says so.
fn listed(state: &State, order: &FakeOrder) -> Value {
    let mut value = order_json(order);
    if state.unreadable.contains(&order.id) {
        value["filledAmount"] = json!(7);
    }
    if state.unreadable_client_ids.contains(&order.id) {
        value["clientOrderId"] = json!(5);
    }
    value
}

fn trade_json(trade: &FakeTrade) -> Value {
    let amount = dec(&trade.amount);
    let fee = amount * dec(&trade.price) * dec("0.0025");
    json!({
        "id": trade.id, "orderId": trade.order_id, "timestamp": trade.time_ms,
        "market": trade.market, "side": trade.side, "amount": trade.amount, "price": trade.price,
        "taker": true, "fee": fee.round_dp(2).to_string(), "feeCurrency": "EUR", "settled": true
    })
}

fn refusal(status: u16, code: i64, message: &str) -> Reply {
    Reply::json(
        status,
        json!({"errorCode": code, "error": message}).to_string(),
    )
}

fn decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn params(text: &str) -> HashMap<String, String> {
    text.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode_component(k), decode_component(v)))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the signature of a request has to be.
fn expected_signature(timestamp: &str, method: &str, target: &str, body: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, API_SECRET.as_bytes());
    hex(hmac::sign(
        &key,
        format!("{timestamp}{method}{target}{body}").as_bytes(),
    )
    .as_ref())
}

fn is_public(path: &str) -> bool {
    matches!(path, "/v2/time" | "/v2/markets" | "/v2/assets") || path.starts_with("/v2/ticker/")
}

struct FakeMarket {
    name: &'static str,
    status: &'static str,
    tick: &'static str,
    bid: &'static str,
    ask: &'static str,
}

const MARKETS: [FakeMarket; 3] = [
    FakeMarket {
        name: MARKET,
        status: "trading",
        tick: "1.00",
        bid: "49999.00",
        ask: "50001.00",
    },
    FakeMarket {
        name: OTHER_MARKET,
        status: "trading",
        tick: "0.01",
        bid: "2999.99",
        ask: "3000.01",
    },
    FakeMarket {
        name: HALTED_MARKET,
        status: "halted",
        tick: "0.0001",
        bid: "1.0000",
        ask: "1.0001",
    },
];

fn market_of(name: &str) -> Option<&'static FakeMarket> {
    MARKETS.iter().find(|m| m.name == name)
}

fn market_json(market: &FakeMarket) -> Value {
    let (base, quote) = market.name.split_once('-').unwrap_or((market.name, "EUR"));
    json!({
        "market": market.name, "status": market.status, "base": base, "quote": quote,
        "pricePrecision": null, "minOrderInBaseAsset": "0.00012497",
        "minOrderInQuoteAsset": "5.00", "maxOrderInBaseAsset": "24993.76982287",
        "maxOrderInQuoteAsset": "1000000000.00", "quantityDecimals": 8, "notionalDecimals": 2,
        "tickSize": market.tick, "maxOpenOrders": 400, "feeCategory": "A",
        "orderTypes": ["market", "limit", "stopLoss", "stopLossLimit", "takeProfit", "takeProfitLimit"]
    })
}

impl FakeBitvavo {
    pub fn start() -> Self {
        Self::start_announcing(None)
    }

    pub fn start_announcing(announce: Option<Pusher>) -> Self {
        let state = Arc::new(Mutex::new(State {
            announce,
            ..State::default()
        }));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            state
                .requests_seen
                .push(format!("{} {}", request.method, request.path()));
            if is_public(request.path()) {
                if request.header("bitvavo-access-key").is_some()
                    || request.header("bitvavo-access-signature").is_some()
                {
                    state.keyed_public_requests += 1;
                }
            } else if let Some(reply) = check_auth(&mut state, request) {
                return reply;
            }
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                // Bitvavo sends no Retry-After: it names the time the counter resets.
                let resets_at = SystemClock.now_ms() + state.rate_limit_reset_in_ms;
                if state.rate_limit_time_in_text_only {
                    return refusal(
                        429,
                        105,
                        &format!(
                            "Your IP or API key has been banned for not respecting the rate limit. The ban expires at {resets_at}."
                        ),
                    );
                }
                return refusal(429, 105, "Rate limit exceeded. Try again in a minute.")
                    .with_header(
                        "bitvavo-ratelimit-resetat",
                        &(SystemClock.now_ms() + state.rate_limit_reset_in_ms).to_string(),
                    );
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

    /// Changes an order at the exchange (as if it traded or was cancelled) without telling any
    /// stream. Adds a trade when the filled amount grows.
    pub fn set_order(&self, id: &str, status: &str, filled: &str) {
        self.with_state(|state| {
            let index = state
                .orders
                .iter()
                .position(|o| o.id == id)
                .expect("a known order");
            let before = dec(&state.orders[index].filled);
            let after = dec(filled);
            let now = SystemClock.now_ms();
            state.orders[index].status = bitvavo_status(status, filled).to_owned();
            state.orders[index].filled = filled.to_owned();
            state.orders[index].updated_ms = now;
            if after > before {
                let n = u64::try_from(state.trades.len()).unwrap_or(0) + 1;
                let order = &state.orders[index];
                let trade = FakeTrade {
                    id: format!("f{n:07}-0000-4000-8000-000000000000"),
                    order_id: order.id.clone(),
                    market: order.market.clone(),
                    side: order.side.clone(),
                    amount: (after - before).to_string(),
                    price: order.price.clone().unwrap_or_else(|| PRICE.to_owned()),
                    // Never in the future: a list asked for "up to now" must contain it.
                    time_ms: now,
                };
                state.trades.push(trade);
            }
        });
    }

    pub fn posts_to_create(&self) -> usize {
        self.with_state(|s| {
            s.requests_seen
                .iter()
                .filter(|r| r.as_str() == "POST /v2/order")
                .count()
        })
    }
}

/// What a conformance scenario calls a status, in Bitvavo's words.
fn bitvavo_status(status: &str, filled: &str) -> &'static str {
    match status {
        "FILLED" => "filled",
        "CANCELLED" | "CANCELED" => "canceled",
        _ if dec(filled) > Decimal::ZERO => "partiallyFilled",
        _ => "new",
    }
}

/// `None` when the request is authentic; otherwise Bitvavo's refusal.
fn check_auth(state: &mut State, request: &RecordedRequest) -> Option<Reply> {
    let header = |name: &str| request.header(name).unwrap_or_default().to_owned();
    let (key, signature, timestamp, window) = (
        header("bitvavo-access-key"),
        header("bitvavo-access-signature"),
        header("bitvavo-access-timestamp"),
        header("bitvavo-access-window"),
    );
    let refuse = |state: &mut State, code: i64, message: &str| {
        state.refused_signatures += 1;
        Some(refusal(403, code, message))
    };
    if key.is_empty() {
        return refuse(state, 300, "Authentication is required for this endpoint.");
    }
    if state.revoked || key != API_KEY {
        return refuse(state, 305, "No active API key found.");
    }
    if state.late_next > 0 {
        state.late_next -= 1;
        return refuse(state, 304, "The Bitvavo-Access-Window is exceeded.");
    }
    let stamped: i64 = timestamp.parse().unwrap_or(0);
    let now = SystemClock.now_ms();
    let window: i64 = window.parse().unwrap_or(WINDOW_MS);
    if state.enforce_window && (now - stamped).abs() > window.min(60_000) {
        return refuse(state, 304, "The Bitvavo-Access-Window is exceeded.");
    }
    if signature != expected_signature(&timestamp, &request.method, &request.target, &request.body)
    {
        return refuse(state, 309, "The signature is invalid.");
    }
    None
}

fn next_order(state: &mut State) -> u64 {
    state.next_id += 1;
    state.next_id
}

fn route(state: &mut State, request: &RecordedRequest) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    let query = params(request.query());
    if matches!(method, "POST" | "PUT" | "DELETE")
        && path == "/v2/order"
        && let Some(status) = state.status_for_next_write.take()
    {
        return refusal(status, 0, "internal error");
    }
    if state.view_only
        && matches!(
            path,
            "/v2/ordersOpen" | "/v2/orders" | "/v2/order" | "/v2/trades"
        )
    {
        return refusal(403, 310, "The API key does not have trading rights.");
    }
    match (method, path) {
        ("GET", "/v2/time") => {
            let now = SystemClock.now_ms();
            Reply::json(
                200,
                json!({"time": now, "timeNs": now * 1_000_000}).to_string(),
            )
        }
        ("GET", "/v2/markets") => match query.get("market") {
            Some(name) => match market_of(name) {
                Some(market) => Reply::json(200, market_json(market).to_string()),
                None => refusal(400, 205, "market parameter is invalid."),
            },
            None => Reply::json(
                200,
                Value::Array(MARKETS.iter().map(market_json).collect()).to_string(),
            ),
        },
        ("GET", "/v2/ticker/book") => match query.get("market").and_then(|m| market_of(m)) {
            Some(market) => Reply::json(
                200,
                json!({"market": market.name, "bid": market.bid, "bidSize": "1.5",
                    "ask": market.ask, "askSize": "2.5"})
                .to_string(),
            ),
            None => refusal(400, 205, "market parameter is invalid."),
        },
        ("GET", "/v2/ticker/price") => match query.get("market").and_then(|m| market_of(m)) {
            Some(market) => Reply::json(
                200,
                json!({"market": market.name, "price": PRICE}).to_string(),
            ),
            None => refusal(400, 205, "market parameter is invalid."),
        },
        ("GET", "/v2/balance") => Reply::json(
            200,
            json!([
                {"symbol": "EUR", "available": "10000.00", "inOrder": "0"},
                {"symbol": "BTC", "available": "1.5", "inOrder": "0.25"},
                {"symbol": "DOGE", "available": "0", "inOrder": "0"}
            ])
            .to_string(),
        ),
        ("GET", "/v2/account/fees") => Reply::json(
            200,
            json!({"tier": "0", "volume": "10000.00", "taker": "0.0025", "maker": "0.0015"})
                .to_string(),
        ),
        ("POST", "/v2/order") => create(state, request),
        ("PUT", "/v2/order") => update(state, request),
        ("DELETE", "/v2/order") => {
            state.cancel_queries.push(request.query().to_owned());
            cancel(state, &query)
        }
        ("GET", "/v2/order") => match find(state, &query) {
            Ok(index) => Reply::json(200, listed(state, &state.orders[index]).to_string()),
            Err(reply) => reply,
        },
        ("GET", "/v2/ordersOpen") => list_orders(state, &query, true),
        ("GET", "/v2/orders") => list_orders(state, &query, false),
        ("GET", "/v2/trades") => list_trades(state, &query),
        _ => Reply::json(404, "404 page not found"),
    }
}

fn find(state: &State, query: &HashMap<String, String>) -> Result<usize, Reply> {
    // By client id when it is given: it wins over an order id.
    if let Some(client) = query.get("clientOrderId") {
        let Some(market) = query.get("market") else {
            return Err(refusal(400, 203, "market parameter is required."));
        };
        return state
            .orders
            .iter()
            .position(|o| {
                &o.client_id == client
                    && &o.market == market
                    && (!state.direct_lookup_open_only || is_working(&o.status))
            })
            .ok_or_else(|| refusal(404, 240, "No order found."));
    }
    let (Some(market), Some(id)) = (query.get("market"), query.get("orderId")) else {
        return Err(refusal(
            400,
            203,
            "market and orderId parameters are required.",
        ));
    };
    state
        .orders
        .iter()
        .position(|o| &o.id == id && &o.market == market)
        .ok_or_else(|| refusal(404, 240, "No order found."))
}

fn create(state: &mut State, request: &RecordedRequest) -> Reply {
    let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
        return refusal(400, 201, "Invalid request body.");
    };
    state.order_bodies.push(body.clone());
    if state.refuse_create {
        state.refuse_create = false;
        return refusal(
            400,
            216,
            "You do not have sufficient balance to complete this operation.",
        );
    }
    if body.get("operatorId").and_then(Value::as_i64).is_none() {
        return refusal(400, 203, "operatorId parameter is required.");
    }
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::to_owned);
    let market_name = text("market").unwrap_or_default();
    let Some(market) = market_of(&market_name) else {
        return refusal(400, 205, "market parameter is invalid.");
    };
    if market.status != "trading" {
        return refusal(409, 431, "This market is not trading at the moment.");
    }
    let client_id = text("clientOrderId").unwrap_or_default();
    if state.orders.iter().any(|o| o.client_id == client_id) {
        return refusal(400, 220, "clientOrderId is already used.");
    }
    let kind = text("orderType").unwrap_or_default();
    let tick = dec(market.tick);
    if let Some(price) = text("price")
        && tick > Decimal::ZERO
        && dec(&price) % tick != Decimal::ZERO
    {
        return refusal(400, 422, "price is not a multiple of the tick size.");
    }
    if text("amount").is_none() && text("amountQuote").is_none() {
        return refusal(400, 203, "amount or amountQuote is required.");
    }
    let n = next_order(state);
    let now = SystemClock.now_ms();
    let waiting = kind.starts_with("stop") || kind.starts_with("takeProfit");
    let mut order = FakeOrder {
        id: uuid(n),
        client_id,
        market: market_name,
        side: text("side").unwrap_or_default(),
        tif: text("timeInForce").unwrap_or_else(|| "GTC".to_owned()),
        amount: text("amount"),
        amount_quote: text("amountQuote"),
        price: text("price"),
        trigger: text("triggerAmount"),
        post_only: body
            .get("postOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        status: if waiting { "awaitingTrigger" } else { "new" }.to_owned(),
        filled: "0".to_owned(),
        created_ms: now,
        updated_ms: now,
        kind,
    };
    // A market order fills at once, at the best price on its side.
    if order.kind == "market" {
        let price = if order.side == "buy" {
            market.ask
        } else {
            market.bid
        };
        let amount = order.amount.clone().unwrap_or_else(|| {
            let quote = dec(order.amount_quote.as_deref().unwrap_or("0"));
            (quote / dec(price)).round_dp(8).to_string()
        });
        order.price = Some(price.to_owned());
        order.amount = Some(amount.clone());
        order.status = "filled".to_owned();
        order.filled = amount.clone();
        let trades = u64::try_from(state.trades.len()).unwrap_or(0) + 1;
        state.trades.push(FakeTrade {
            id: format!("f{trades:07}-0000-4000-8000-000000000000"),
            order_id: order.id.clone(),
            market: order.market.clone(),
            side: order.side.clone(),
            amount,
            price: price.to_owned(),
            time_ms: now,
        });
    }
    state.orders.push(order.clone());
    announce(state, &order);
    // The failure a test asked for, after the order was made.
    if let Some(status) = state.status_after_create.take() {
        refusal(status, 0, "internal error")
    } else if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        Reply::Drop
    } else {
        Reply::json(200, order_json(&order).to_string())
    }
}

fn update(state: &mut State, request: &RecordedRequest) -> Reply {
    let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
        return refusal(400, 201, "Invalid request body.");
    };
    state.update_bodies.push(body.clone());
    if body.get("operatorId").and_then(Value::as_i64).is_none() {
        return refusal(400, 203, "operatorId parameter is required.");
    }
    let query: HashMap<String, String> = ["market", "orderId"]
        .into_iter()
        .filter_map(|k| {
            body.get(k)
                .and_then(Value::as_str)
                .map(|v| (k.to_owned(), v.to_owned()))
        })
        .collect();
    let index = match find(state, &query) {
        Ok(index) => index,
        Err(reply) => return reply,
    };
    if !is_working(&state.orders[index].status) {
        if state.not_active_is_233 {
            return refusal(
                400,
                233,
                "Order must be active (status new or partiallyFilled) to allow updating/cancelling.",
            );
        }
        return refusal(404, 240, "No order found. The order is not open.");
    }
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::to_owned);
    let (amount, price, trigger) = (text("amount"), text("price"), text("triggerAmount"));
    if amount.is_none() && price.is_none() && trigger.is_none() {
        return refusal(400, 232, "At least one of the parameters must be changed.");
    }
    let order = &mut state.orders[index];
    if amount.is_some() {
        order.amount = amount;
    }
    if price.is_some() {
        order.price = price;
    }
    if trigger.is_some() {
        order.trigger = trigger;
    }
    order.updated_ms = SystemClock.now_ms();
    let mut shown = order.clone();
    announce(state, &shown);
    if state.new_id_on_update {
        shown.id = uuid(900_000 + u64::try_from(index).unwrap_or(0));
    }
    Reply::json(200, order_json(&shown).to_string())
}

fn cancel(state: &mut State, query: &HashMap<String, String>) -> Reply {
    if !query.contains_key("operatorId") {
        return refusal(400, 203, "operatorId parameter is required.");
    }
    match find(state, query) {
        Ok(index) if is_working(&state.orders[index].status) => {
            state.orders[index].status = "canceled".to_owned();
            state.orders[index].updated_ms = SystemClock.now_ms();
            announce(state, &state.orders[index]);
            Reply::json(200, json!({"orderId": state.orders[index].id}).to_string())
        }
        Ok(_) if state.not_active_is_233 => refusal(
            400,
            233,
            "Order must be active (status new or partiallyFilled) to allow updating/cancelling.",
        ),
        Ok(_) => refusal(404, 240, "No order found. The order is no longer active."),
        Err(reply) => reply,
    }
}

fn limit_of(query: &HashMap<String, String>, default: usize) -> usize {
    query
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(default)
        .clamp(1, 1000)
}

fn list_orders(state: &State, query: &HashMap<String, String>, open_only: bool) -> Reply {
    let market = query.get("market");
    if !open_only && market.is_none() {
        return refusal(400, 203, "market parameter is required.");
    }
    if let Some(market) = market
        && market_of(market).is_none()
    {
        return refusal(400, 205, "market parameter is invalid.");
    }
    let (start, end) = (
        query.get("start").and_then(|v| v.parse::<i64>().ok()),
        query.get("end").and_then(|v| v.parse::<i64>().ok()),
    );
    let mut rows: Vec<&FakeOrder> = state
        .orders
        .iter()
        .filter(|o| !open_only || is_working(&o.status))
        .filter(|o| market.is_none_or(|m| m == &o.market))
        .filter(|o| {
            start.is_none_or(|s| o.created_ms >= s)
                && end.is_none_or(|e| {
                    if state.end_exclusive {
                        o.created_ms < e
                    } else {
                        o.created_ms <= e
                    }
                })
        })
        .collect();
    rows.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then(b.id.cmp(&a.id)));
    let page: Vec<Value> = rows
        .into_iter()
        .take(limit_of(query, 500))
        .map(|order| listed(state, order))
        .collect();
    Reply::json(200, Value::Array(page).to_string())
}

fn list_trades(state: &mut State, query: &HashMap<String, String>) -> Reply {
    let Some(market) = query.get("market") else {
        return refusal(400, 203, "market parameter is required.");
    };
    if market_of(market).is_none() {
        return refusal(400, 205, "market parameter is invalid.");
    }
    state.trade_markets.push(market.clone());
    let start = query.get("start").and_then(|v| v.parse::<i64>().ok());
    let end = query.get("end").and_then(|v| v.parse::<i64>().ok());
    if let (Some(start), Some(end)) = (start, end) {
        state.widest_trade_window_ms = state.widest_trade_window_ms.max(end - start);
        // The documented limit of the trade list, read strictly: "cannot be more than 24 hours",
        // so not even exactly a day.
        if end - start >= DAY_MS {
            return refusal(400, 205, "end - start must not exceed 24 hours.");
        }
    }
    let mut rows: Vec<&FakeTrade> = state
        .trades
        .iter()
        .filter(|t| &t.market == market)
        .filter(|t| {
            start.is_none_or(|s| t.time_ms >= s)
                && end.is_none_or(|e| {
                    if state.end_exclusive {
                        t.time_ms < e
                    } else {
                        t.time_ms <= e
                    }
                })
        })
        .collect();
    rows.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then(b.id.cmp(&a.id)));
    let page: Vec<Value> = rows
        .into_iter()
        .take(limit_of(query, 500))
        .map(trade_json)
        .collect();
    Reply::json(200, Value::Array(page).to_string())
}

// ---- The account stream --------------------------------------------------------------------------

/// A fake of Bitvavo's WebSocket: accepts connections, checks the `authenticate` message's key
/// and signature, answers `subscribe`, then relays whatever a test pushes. Its frames are text.
pub struct FakeStream {
    pub url: String,
    inner: Arc<StreamInner>,
    thread: Option<JoinHandle<()>>,
    address: String,
}

#[derive(Default)]
struct StreamInner {
    stop: AtomicBool,
    /// Bumped to make every connection close.
    generation: AtomicU64,
    connections: AtomicU64,
    requests: Mutex<Vec<Value>>,
    outbox: Mutex<VecDeque<String>>,
    /// Stop reading and writing altogether (a dead feed: not even a pong comes back).
    frozen: AtomicBool,
    /// Answer every subscription with this error (code, text) instead of subscribing.
    subscribe_error: Mutex<Option<(i64, String)>>,
}

impl FakeStream {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("address").to_string();
        let inner = Arc::new(StreamInner::default());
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
            url: format!("ws://{address}/v2/"),
            inner,
            thread: Some(thread),
            address,
        }
    }

    /// The requests clients sent, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.inner.requests.lock().expect("requests").clone()
    }

    pub fn connections(&self) -> u64 {
        self.inner.connections.load(Ordering::SeqCst)
    }

    /// Queues an `order` event (the order's fields beside the event's name).
    pub fn push_order(&self, order: &Value) {
        let mut message = order.clone();
        message["event"] = json!("order");
        self.push_raw(&message.to_string());
    }

    /// A function that queues an `order` event, for the REST fake to announce its changes with.
    pub fn pusher(&self) -> Pusher {
        let inner = Arc::clone(&self.inner);
        Arc::new(move |order: &Value| {
            let mut message = order.clone();
            message["event"] = json!("order");
            inner
                .outbox
                .lock()
                .expect("outbox")
                .push_back(message.to_string());
        })
    }

    /// Queues a raw message for every open connection.
    pub fn push_raw(&self, text: &str) {
        self.inner
            .outbox
            .lock()
            .expect("outbox")
            .push_back(text.to_owned());
    }

    /// Closes every open connection (the client should reconnect).
    pub fn drop_connections(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// From now on, refuse every subscription with this error code and text.
    pub fn refuse_subscriptions(&self, code: i64, text: &str) {
        *self.inner.subscribe_error.lock().expect("subscribe_error") =
            Some((code, text.to_owned()));
    }

    /// From now on, say nothing and read nothing: no answer, no pong.
    pub fn freeze(&self, frozen: bool) {
        self.inner.frozen.store(frozen, Ordering::SeqCst);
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

fn serve_socket(stream: std::net::TcpStream, inner: &StreamInner) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    inner.connections.fetch_add(1, Ordering::SeqCst);
    let generation = inner.generation.load(Ordering::SeqCst);
    let mut authorized = false;
    let mut listening = false;
    let send = |socket: &mut tungstenite::WebSocket<std::net::TcpStream>, value: &Value| {
        socket
            .send(tungstenite::Message::text(value.to_string()))
            .is_ok()
    };
    loop {
        if inner.stop.load(Ordering::SeqCst)
            || inner.generation.load(Ordering::SeqCst) != generation
        {
            let _ = socket.close(None);
            let _ = socket.flush();
            return;
        }
        if inner.frozen.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        match socket.read() {
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(request) = serde_json::from_str::<Value>(text.as_str()) {
                    inner
                        .requests
                        .lock()
                        .expect("requests")
                        .push(request.clone());
                    match request["action"].as_str() {
                        Some("authenticate") => {
                            let stamp = request["timestamp"].as_i64().unwrap_or(0);
                            let wanted =
                                expected_signature(&stamp.to_string(), "GET", "/v2/websocket", "");
                            let refused = if request["key"] != API_KEY {
                                Some((305, "No active API key found."))
                            } else if request["signature"] != wanted.as_str() {
                                Some((309, "The signature is invalid."))
                            } else {
                                None
                            };
                            authorized = refused.is_none();
                            let message = match refused {
                                None => json!({"event": "authenticate", "authenticated": true}),
                                Some((code, text)) => {
                                    json!({"action": "authenticate", "errorCode": code, "error": text})
                                }
                            };
                            if !send(&mut socket, &message) || !authorized {
                                let _ = socket.close(None);
                                let _ = socket.flush();
                                return;
                            }
                        }
                        Some("subscribe") => {
                            let refusal = inner
                                .subscribe_error
                                .lock()
                                .expect("subscribe_error")
                                .clone();
                            let message = if let Some((code, text)) = refusal {
                                json!({"action": "subscribe", "errorCode": code, "error": text})
                            } else if authorized {
                                listening = true;
                                json!({"event": "subscribed",
                                    "subscriptions": {"account": [MARKET, OTHER_MARKET]}})
                            } else {
                                json!({"action": "subscribe", "errorCode": 300,
                                    "error": "Authentication is required for this endpoint."})
                            };
                            if !send(&mut socket, &message) {
                                return;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(tungstenite::Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
        if listening {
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
pub struct BitvavoExchange {
    pub rest: FakeBitvavo,
    pub stream: FakeStream,
}

impl BitvavoExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeBitvavo::start(),
            stream: FakeStream::start(),
        }
    }

    /// An exchange that announces down the stream every change it makes itself, as Bitvavo
    /// does: a new order, a cancel, an update.
    pub fn start_pushing() -> Self {
        let stream = FakeStream::start();
        Self {
            rest: FakeBitvavo::start_announcing(Some(stream.pusher())),
            stream,
        }
    }

    /// An order's id here is the compound `MARKET:uuid` the adapter shows.
    fn raw_id(id: &str) -> &str {
        id.split_once(':').map_or(id, |(_, uuid)| uuid)
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let uuid = Self::raw_id(id);
        let mut order = self.rest.with_state(|s| {
            s.orders
                .iter()
                .find(|o| o.id == uuid)
                .map(order_json)
                .expect("a known order")
        });
        order["status"] = json!(bitvavo_status(status, filled));
        order["filledAmount"] = json!(filled);
        self.stream.push_order(&order);
    }
}

impl crate::testing::conformance::Exchange for BitvavoExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Bitvavo
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(account_id())
    }

    fn env(&self, clock: Arc<dyn crate::adapter::Clock>) -> crate::adapter::Env {
        crate::adapter::Env::default()
            .with_clock(clock)
            .with_loopback_base_url(self.rest.url())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(Duration::from_millis(2))
    }

    fn draft(&self) -> crate::model::types::OrderDraft {
        use crate::model::types::{OrderDraft, OrderKind, ProductId, Side, TimeInForce};
        // 0.001 BTC at 50000 is 50 EUR: above Bitvavo's 5 EUR minimum.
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
            *price = "50000.5".parse().expect("decimal");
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
        self.rest.with_state(|s| {
            s.orders
                .iter()
                .map(|o| format!("{}:{}", o.market, o.id))
                .collect()
        })
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, announce: bool) {
        self.rest.set_order(Self::raw_id(id), status, filled);
        if announce {
            self.announce(id, status, filled);
        }
    }

    fn announce_again(&self, id: &str, status: &str, filled: &str) {
        self.announce(id, status, filled);
    }

    fn cancel_will_fail_because_filled(&self) {
        // The order is already filled in the fake, so Bitvavo's "no such open order" (240) is
        // what the cancel is answered with.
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
