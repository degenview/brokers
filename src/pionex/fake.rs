//! A stateful stand-in for Pionex's spot Trade API and account stream, for tests. It keeps orders
//! and trades, checks the key, the timestamp and the signature of every private request the way
//! Pionex documents it, and replies in the shapes of Pionex's documentation. Behaviour switches let
//! a test model the failures that matter: an order accepted whose reply is lost, a refusal, a rate
//! limit, a revoked key, a clock that is off.
//!
//! The orders, trades, balances and stream messages are **constructed from the documentation, not
//! captured from the live service** (the public market answers and the refusals are, see
//! `fixtures/`); nothing that needs a real key was ever read.

use std::collections::{BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signer::{PionexSigner, is_public};
use super::{FIELD_API_KEY, FIELD_API_SECRET};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::loopback::LoopbackServer;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "fakePionexKey0123456789abcdefghijklmnop";
pub const SECRET_KEY: &str = "fakePionexSecret-ZYXWVUTSRQPONMLKJIHGFE";
/// The first order number, past 2^53, so that a number read as a float would be noticed.
const FIRST_ORDER: u64 = 1_797_949_790_285_000_000;
const MARKET: &str = "BTC_USDT";
const PRICE: &str = "90000.00";
/// How far Pionex lets a timestamp be off, either way.
const WINDOW_MS: i64 = 20_000;
/// The markets listed, with what one of each costs.
const MARKETS: [(&str, &str); 4] = [
    (MARKET, PRICE),
    ("ETH_USDT", "3000.00"),
    ("SOL_USDT", "150.00"),
    ("ETH_BTC", "0.03"),
];

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_API_SECRET, SECRET_KEY)
}

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap_or_default()
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: u64,
    pub symbol: String,
    pub client: String,
    pub side: String,
    pub kind: String,
    pub price: String,
    pub size: String,
    /// The amount to spend of a market buy.
    pub amount: String,
    pub filled: String,
    pub ioc: bool,
    pub open: bool,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl FakeOrder {
    /// The coin this order freezes, and how much of it.
    fn frozen(&self) -> (String, Decimal) {
        let (base, quote) = self.symbol.split_once('_').unwrap_or_default();
        let left = decimal(&self.size) - decimal(&self.filled);
        if self.side == "BUY" {
            (quote.to_owned(), left * decimal(&self.price))
        } else {
            (base.to_owned(), left)
        }
    }

    fn json(&self) -> Value {
        let price = if self.kind == "MARKET" {
            price_of(&self.symbol)
        } else {
            &self.price
        };
        json!({
            "orderId": self.id, "symbol": self.symbol, "type": self.kind, "side": self.side,
            "price": self.price, "size": self.size, "amount": self.amount,
            "filledSize": self.filled,
            "filledAmount": (decimal(&self.filled) * decimal(price)).to_string(),
            "fee": "0", "feeCoin": "", "status": if self.open { "OPEN" } else { "CLOSED" },
            "IOC": self.ioc, "clientOrderId": self.client, "source": "API",
            "createTime": self.created_ms, "updateTime": self.updated_ms
        })
    }

    /// The order as the stream carries it: without its amount and source.
    fn message(&self) -> Value {
        let mut data = self.json();
        if let Some(fields) = data.as_object_mut() {
            fields.remove("amount");
            fields.remove("source");
        }
        json!({"topic": "ORDER", "symbol": self.symbol, "data": data,
            "timestamp": SystemClock.now_ms()})
    }
}

#[derive(Clone, Debug)]
pub struct FakeFill {
    pub id: u64,
    pub order_id: u64,
    pub symbol: String,
    pub side: String,
    pub price: String,
    pub size: String,
    pub time_ms: i64,
}

pub struct State {
    pub orders: Vec<FakeOrder>,
    pub fills: Vec<FakeFill>,
    /// What the account holds of each coin, frozen parts included.
    pub holdings: Vec<(String, Decimal)>,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the funds would be.
    pub refuse_create: bool,
    /// Answer the next N requests with HTTP 429.
    pub rate_limit_next: usize,
    /// Answer every private request as a key that does not exist would be.
    pub revoked: bool,
    /// The key may read but not trade.
    pub view_only_key: bool,
    /// Create the next order, then answer it with this HTTP status instead of success.
    pub status_after_create: Option<u16>,
    /// Answer the next write with this body in a 200, doing nothing.
    pub answer_next_write: Option<Value>,
    /// Refuse every cancel, whatever the order is.
    pub cancel_refused: bool,
    /// Say that no order has the client id asked for.
    pub client_id_lookup_blind: bool,
    /// Announce every change on the fake stream, as Pionex does.
    pub push_sink: Option<PushSink>,
    /// How far Pionex's clock is ahead of this computer's.
    pub clock_skew_ms: i64,
    /// Refuse a timestamp outside the window, as Pionex does. Off by default: the conformance suite
    /// drives the connection with a clock it moves by hand, which Pionex's own does not follow.
    pub enforce_window: bool,
    /// Refuse these paths with this code.
    pub refuse_reads: Vec<(String, String)>,
    /// Fail the next read of the open orders of this market for good (HTTP 400).
    pub fail_open_orders_of: Option<String>,
    /// Answer every read with HTTP 502.
    pub bad_gateway: bool,
    /// Answer these paths with a success that carries no list at all.
    pub omit_lists: Vec<String>,
    /// Answer the market endpoints as Pionex's live service did (the files in `fixtures/`).
    pub live_market_data: bool,
    next_id: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            orders: Vec::new(),
            fills: Vec::new(),
            holdings: vec![
                ("USDT".to_owned(), Decimal::from(10_000)),
                ("BTC".to_owned(), Decimal::new(5, 1)),
            ],
            drop_reply_after_create: false,
            refuse_create: false,
            rate_limit_next: 0,
            revoked: false,
            view_only_key: false,
            status_after_create: None,
            answer_next_write: None,
            cancel_refused: false,
            client_id_lookup_blind: false,
            push_sink: None,
            clock_skew_ms: 0,
            enforce_window: false,
            refuse_reads: Vec::new(),
            fail_open_orders_of: None,
            bad_gateway: false,
            omit_lists: Vec::new(),
            live_market_data: false,
            next_id: 0,
        }
    }
}

impl State {
    fn number(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Adds an order made somewhere else (Pionex's own app), without announcing it.
    pub fn add_order(&mut self, symbol: &str, side: &str, price: &str, size: &str) -> u64 {
        let id = FIRST_ORDER + self.number();
        let now = SystemClock.now_ms();
        self.orders.push(FakeOrder {
            id,
            symbol: symbol.to_owned(),
            client: String::new(),
            side: side.to_owned(),
            kind: "LIMIT".to_owned(),
            price: price.to_owned(),
            size: size.to_owned(),
            amount: String::new(),
            filled: "0".to_owned(),
            ioc: false,
            open: true,
            created_ms: now,
            updated_ms: now,
        });
        id
    }

    /// Lets an order trade up to `filled`, and adds the trade.
    fn fill(&mut self, id: u64, filled: &str, price: &str) {
        let trade = self.number();
        let Some(order) = self.orders.iter_mut().find(|order| order.id == id) else {
            return;
        };
        let size = decimal(filled) - decimal(&order.filled);
        filled.clone_into(&mut order.filled);
        order.updated_ms = SystemClock.now_ms();
        if size > Decimal::ZERO {
            self.fills.push(FakeFill {
                id: trade,
                order_id: id,
                symbol: order.symbol.clone(),
                side: order.side.clone(),
                price: price.to_owned(),
                size: size.to_string(),
                time_ms: SystemClock.now_ms(),
            });
        }
    }

    fn balances(&self) -> Value {
        let rows: Vec<Value> = self
            .holdings
            .iter()
            .map(|(coin, total)| {
                let frozen: Decimal = self
                    .orders
                    .iter()
                    .filter(|order| order.open)
                    .map(FakeOrder::frozen)
                    .filter(|(frozen_coin, _)| frozen_coin == coin)
                    .map(|(_, amount)| amount)
                    .sum();
                json!({"coin": coin, "free": (*total - frozen).to_string(),
                    "frozen": frozen.to_string()})
            })
            .collect();
        json!({"balances": rows})
    }

    fn announce(&self, id: u64) {
        if let Some(sink) = &self.push_sink
            && let Some(order) = self.orders.iter().find(|order| order.id == id)
        {
            push(&sink.0, &order.message());
            let mut data = self.balances();
            data["timestamp"] = json!(SystemClock.now_ms());
            push(
                &sink.0,
                &json!({"topic": "BALANCE", "data": data, "timestamp": SystemClock.now_ms()}),
            );
        }
    }
}

fn price_of(symbol: &str) -> &'static str {
    MARKETS
        .iter()
        .find(|(market, _)| *market == symbol)
        .map_or("0", |(_, price)| price)
}

pub struct FakePionex {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

impl FakePionex {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                return Reply::json(429, "");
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
    /// stream. Adds a trade when the filled size grows.
    pub fn set_order(&self, id: &str, open: bool, filled: &str) {
        let (_, number) = super::mapping::split_id(id).expect("a compound order id");
        self.with_state(|state| {
            state.fill(number, filled, PRICE);
            let order = state
                .orders
                .iter_mut()
                .find(|order| order.id == number)
                .expect("a known order");
            order.open = open;
        });
    }

    /// The requests made, as `METHOD path`.
    pub fn seen(&self) -> Vec<String> {
        self.server
            .requests()
            .iter()
            .map(|request| format!("{} {}", request.method, request.path()))
            .collect()
    }

    pub fn posts_to_create(&self) -> usize {
        self.seen()
            .iter()
            .filter(|request| *request == "POST /api/v1/trade/order")
            .count()
    }
}

/// Pionex's envelope for a refusal: HTTP 200 and a code.
pub(super) fn refusal(code: &str, message: &str) -> Reply {
    Reply::json(
        200,
        json!({"result": false, "code": code, "message": message}).to_string(),
    )
}

pub(super) fn success(state: &State, data: &Value) -> Reply {
    Reply::json(
        200,
        json!({"result": true, "data": data,
            "timestamp": SystemClock.now_ms() + state.clock_skew_ms})
        .to_string(),
    )
}

pub(super) fn parameter<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

/// Checks the key, the signature and the timestamp window, in the order Pionex does (read live).
fn authenticate(request: &RecordedRequest, state: &State) -> Option<Reply> {
    let Some(key) = request.header("pionex-key") else {
        return Some(refusal("APIKEY_LOST", "Apikey lost"));
    };
    let Some(signature) = request.header("pionex-signature") else {
        return Some(refusal("SIGNATURE_LOST", "Signature lost"));
    };
    if key != API_KEY || state.revoked {
        return Some(refusal("INVALID_APIKEY", "key not found"));
    }
    let query = request.query();
    let names: Vec<&str> = query
        .split('&')
        .filter_map(|pair| pair.split_once('=').map(|(name, _)| name))
        .collect();
    let expected = PionexSigner::new(API_KEY, SECRET_KEY).sign_request(
        &request.method,
        request.path(),
        query,
        &request.body,
    );
    if !names.is_sorted() || signature != expected {
        return Some(refusal("INVALID_SIGNATURE", "invalid signature"));
    }
    let timestamp: i64 = parameter(query, "timestamp")
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    let now = SystemClock.now_ms() + state.clock_skew_ms;
    (state.enforce_window && (timestamp - now).abs() > WINDOW_MS).then(|| {
        Reply::json(
            200,
            json!({"result": false, "code": "INVALID_TIMESTAMP", "message": "timestamp expired",
                "timestamp": now})
            .to_string(),
        )
    })
}

fn market_row(symbol: &str) -> Value {
    let (base, quote) = symbol.split_once('_').unwrap_or_default();
    json!({"symbol": symbol, "type": "SPOT", "baseCurrency": base, "quoteCurrency": quote,
        "basePrecision": 6, "quotePrecision": 2, "amountPrecision": 8, "minAmount": "10",
        "minTradeSize": "0.0001", "maxTradeSize": "1000", "minTradeDumping": "0.0001",
        "maxTradeDumping": "100", "enable": true, "buyCeiling": "1.1", "sellFloor": "0.9"})
}

/// The answer the live service gave, for the market it was asked about.
fn recorded(path: &str, symbol: Option<&str>) -> Option<&'static str> {
    Some(match (path, symbol) {
        ("/api/v1/common/symbols", None) => include_str!("fixtures/symbols_selection.json"),
        ("/api/v1/common/symbols", Some(MARKET)) => include_str!("fixtures/symbols_btc_usdt.json"),
        ("/api/v1/common/symbols", _) => include_str!("fixtures/symbols_unknown.json"),
        ("/api/v1/market/bookTickers", Some(MARKET)) => {
            include_str!("fixtures/book_ticker_btc_usdt.json")
        }
        ("/api/v1/market/tickers", Some(MARKET)) => include_str!("fixtures/ticker_btc_usdt.json"),
        ("/api/v1/market/bookTickers" | "/api/v1/market/tickers", _) => {
            include_str!("fixtures/book_ticker_unknown.json")
        }
        _ => return None,
    })
}

fn route(state: &mut State, request: &RecordedRequest) -> Reply {
    let path = request.path();
    let query = request.query();
    if !is_public(path)
        && let Some(refused) = authenticate(request, state)
    {
        return refused;
    }
    let symbol = parameter(query, "symbol").or_else(|| parameter(query, "symbols"));
    if state.live_market_data
        && let Some(body) = recorded(path, symbol)
    {
        return Reply::json(200, body);
    }
    let is_market = |symbol: &str| MARKETS.iter().any(|(market, _)| *market == symbol);
    if request.method == "GET" {
        if state.bad_gateway {
            return Reply::json(502, "");
        }
        if let Some((_, code)) = state
            .refuse_reads
            .iter()
            .find(|(refused, _)| refused == path)
        {
            return refusal(code, "startTime error");
        }
        if path == "/api/v1/trade/openOrders"
            && symbol.is_some()
            && state.fail_open_orders_of.as_deref() == symbol
        {
            state.fail_open_orders_of = None;
            return Reply::json(400, "");
        }
        if state.omit_lists.iter().any(|omitted| omitted == path) {
            return success(state, &json!({}));
        }
        if let Some(symbol) = symbol
            && !is_market(symbol)
        {
            return refusal(
                match path {
                    "/api/v1/common/symbols" => "MARKET_PARAMETER_ERROR",
                    _ if is_public(path) => "MARKET_INVALID_SYMBOL",
                    _ => "TRADE_INVALID_SYMBOL",
                },
                "symbol error",
            );
        }
    }
    let asked = |market: &str| symbol.is_none_or(|symbol| symbol == market);
    let number = parameter(query, "orderId").and_then(|text| text.parse::<u64>().ok());
    match (request.method.as_str(), path) {
        ("GET", "/api/v1/common/symbols") => {
            let rows: Vec<Value> = MARKETS
                .iter()
                .filter(|(market, _)| asked(market))
                .map(|(market, _)| market_row(market))
                .collect();
            success(state, &json!({"symbols": rows}))
        }
        ("GET", "/api/v1/market/bookTickers") => {
            let rows: Vec<Value> = MARKETS
                .iter()
                .filter(|(market, _)| asked(market))
                .map(|(market, price)| {
                    let (price, half) = (decimal(price), Decimal::new(5, 1));
                    json!({"symbol": market, "bidPrice": (price - half).to_string(),
                        "bidSize": "1", "askPrice": (price + half).to_string(), "askSize": "1",
                        "timestamp": SystemClock.now_ms()})
                })
                .collect();
            success(state, &json!({"tickers": rows}))
        }
        ("GET", "/api/v1/market/tickers") => {
            let rows: Vec<Value> = MARKETS
                .iter()
                .filter(|(market, _)| asked(market))
                .map(|(market, price)| {
                    json!({"symbol": market, "time": SystemClock.now_ms(), "open": price,
                        "close": price, "high": price, "low": price, "volume": "10",
                        "amount": (decimal(price) * Decimal::TEN).to_string(), "count": 3})
                })
                .collect();
            success(state, &json!({"tickers": rows}))
        }
        ("GET", "/api/v1/account/balances") => success(state, &state.balances()),
        ("POST", "/api/v1/trade/order") => create(state, request),
        ("DELETE", "/api/v1/trade/order") => cancel(state, request),
        ("GET", "/api/v1/trade/order") => {
            match state.orders.iter().find(|order| number == Some(order.id)) {
                Some(order) => success(state, &order.json()),
                None => refusal("TRADE_ORDER_NOT_FOUND", "order not found"),
            }
        }
        ("GET", "/api/v1/trade/orderByClientOrderId") => {
            let wanted = parameter(query, "clientOrderId").unwrap_or_default();
            match state
                .orders
                .iter()
                .find(|order| !state.client_id_lookup_blind && order.client == wanted)
            {
                Some(order) => success(state, &order.json()),
                None => refusal("TRADE_ORDER_NOT_FOUND", "order not found"),
            }
        }
        ("GET", "/api/v1/trade/openOrders" | "/api/v1/trade/allOrders" | "/api/v1/trade/fills")
            if symbol.is_none() =>
        {
            refusal("TRADE_PARAMETER_ERROR", "symbol is required")
        }
        ("GET", "/api/v1/trade/openOrders") => {
            let rows: Vec<Value> = state
                .orders
                .iter()
                .filter(|order| order.open && asked(&order.symbol))
                .map(FakeOrder::json)
                .collect();
            success(state, &json!({"orders": rows}))
        }
        ("GET", "/api/v1/trade/allOrders") => {
            let limit = parameter(query, "limit")
                .and_then(|text| text.parse().ok())
                .unwrap_or(50);
            if !(1..=200).contains(&limit) {
                return refusal("TRADE_PARAMETER_ERROR", "limit error");
            }
            let mut orders: Vec<&FakeOrder> = state
                .orders
                .iter()
                .filter(|order| asked(&order.symbol) && in_window(query, order.created_ms))
                .collect();
            orders.sort_by_key(|order| std::cmp::Reverse((order.created_ms, order.id)));
            orders.truncate(limit);
            let rows: Vec<Value> = orders.into_iter().map(FakeOrder::json).collect();
            success(state, &json!({"orders": rows}))
        }
        ("GET", "/api/v1/trade/fills") => fills(state, |fill| {
            asked(&fill.symbol) && in_window(query, fill.time_ms)
        }),
        ("GET", "/api/v1/trade/fillsByOrderId") => {
            let from = parameter(query, "fromId").and_then(|text| text.parse::<u64>().ok());
            fills(state, |fill| {
                number == Some(fill.order_id) && from.is_none_or(|from| fill.id < from)
            })
        }
        _ => Reply::json(404, include_str!("fixtures/error_unknown_path.json")),
    }
}

fn in_window(query: &str, ms: i64) -> bool {
    let limit = |name: &str| parameter(query, name).and_then(|text| text.parse::<i64>().ok());
    limit("startTime").is_none_or(|start| ms >= start)
        && limit("endTime").is_none_or(|end| ms <= end)
}

/// The latest hundred trades that `wanted` picks, newest first.
fn fills(state: &State, wanted: impl Fn(&FakeFill) -> bool) -> Reply {
    let mut fills: Vec<&FakeFill> = state.fills.iter().filter(|fill| wanted(fill)).collect();
    fills.sort_by_key(|fill| std::cmp::Reverse((fill.time_ms, fill.id)));
    fills.truncate(100);
    let rows: Vec<Value> = fills
        .into_iter()
        .map(|fill| {
            let (base, _) = fill.symbol.split_once('_').unwrap_or_default();
            json!({"id": fill.id, "orderId": fill.order_id, "symbol": fill.symbol,
                "side": fill.side, "role": "MAKER", "price": fill.price, "size": fill.size,
                "fee": "0.000001", "feeCoin": if fill.side == "BUY" { base } else { "USDT" },
                "timestamp": fill.time_ms})
        })
        .collect();
    success(state, &json!({"fills": rows}))
}

/// Whether `value` has at most `places` decimals and is above zero.
fn fits(value: &str, places: u32) -> bool {
    value
        .parse::<Decimal>()
        .is_ok_and(|value| value > Decimal::ZERO && value.normalize().scale() <= places)
}

fn create(state: &mut State, request: &RecordedRequest) -> Reply {
    if let Some(answer) = state.answer_next_write.take() {
        return Reply::json(200, answer.to_string());
    }
    if state.view_only_key {
        return refusal("PERMISSION_DENIED", "permission denied");
    }
    if state.refuse_create {
        state.refuse_create = false;
        return refusal("TRADE_NOT_ENOUGH_MONEY", "not enough money");
    }
    let body: Value = serde_json::from_str(&request.body).unwrap_or_default();
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
    let (symbol, side, kind, client) = (
        text("symbol"),
        text("side"),
        text("type"),
        text("clientOrderId"),
    );
    if !MARKETS.iter().any(|(market, _)| *market == symbol) {
        return refusal("TRADE_INVALID_SYMBOL", "symbol error");
    }
    if !super::mapping::is_client_id(&client) || !matches!(side.as_str(), "BUY" | "SELL") {
        return refusal("TRADE_PARAMETER_ERROR", "parameter error");
    }
    if state.orders.iter().any(|order| order.client == client) {
        return refusal("TRADE_REPEAT_CLIENT_ORDER_ID", "repeat client order id");
    }
    let accepted = match (kind.as_str(), side.as_str()) {
        ("LIMIT", _) => fits(&text("size"), 6) && fits(&text("price"), 2),
        ("MARKET", "BUY") => fits(&text("amount"), 8) && text("size").is_empty(),
        ("MARKET", _) => fits(&text("size"), 6) && text("amount").is_empty(),
        _ => false,
    };
    if !accepted {
        return refusal("TRADE_PARAMETER_ERROR", "parameter error");
    }
    let id = state.add_order(&symbol, &side, &text("price"), &text("size"));
    let ioc = body["IOC"] == true;
    let mut traded = None;
    if let Some(order) = state.orders.last_mut() {
        order.client = client.clone();
        order.kind.clone_from(&kind);
        order.amount = text("amount");
        order.ioc = ioc;
        // A market order trades at once at the market's price, and an immediate one that does not
        // meet the book ends with nothing: this book never trades by itself.
        order.open = kind == "LIMIT" && !ioc;
        if kind == "MARKET" {
            traded = Some(if side == "BUY" {
                (decimal(&order.amount) / decimal(price_of(&symbol)))
                    .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero)
                    .to_string()
            } else {
                order.size.clone()
            });
        }
    }
    if let Some(filled) = traded {
        state.fill(id, &filled, price_of(&symbol));
    }
    state.announce(id);
    if let Some(status) = state.status_after_create.take() {
        Reply::json(status, "")
    } else if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        Reply::Drop
    } else {
        success(state, &json!({"orderId": id, "clientOrderId": client}))
    }
}

fn cancel(state: &mut State, request: &RecordedRequest) -> Reply {
    if let Some(answer) = state.answer_next_write.take() {
        return Reply::json(200, answer.to_string());
    }
    if state.view_only_key {
        return refusal("PERMISSION_DENIED", "permission denied");
    }
    let body: Value = serde_json::from_str(&request.body).unwrap_or_default();
    let refused = state.cancel_refused;
    let found = state.orders.iter_mut().find(|order| {
        !refused && order.open && body["symbol"] == order.symbol && body["orderId"] == order.id
    });
    let Some(order) = found else {
        return refusal("TRADE_OPERATION_DENIED", "operation denied");
    };
    order.open = false;
    order.updated_ms = SystemClock.now_ms();
    let id = order.id;
    state.announce(id);
    // As documented: a success without any data.
    Reply::json(
        200,
        json!({"result": true, "timestamp": SystemClock.now_ms()}).to_string(),
    )
}

// ---- The account stream --------------------------------------------------------------------------

/// Where the REST fake announces what it changes: the fake stream's queue.
pub struct PushSink(Arc<StreamInner>);

/// A fake of Pionex's private WebSocket: checks the key and the signature in the address, answers
/// subscriptions, sends its heartbeat, and delivers what is pushed to whoever is subscribed. Every
/// frame is binary, as Pionex's are.
pub struct FakeStream {
    pub url: String,
    inner: Arc<StreamInner>,
    _server: LoopbackServer,
}

struct StreamInner {
    stop: AtomicBool,
    /// Bumped to make every connection close.
    generation: AtomicU64,
    connections: AtomicU64,
    requests: Mutex<Vec<Value>>,
    /// The address each connection asked for, in order.
    targets: Mutex<Vec<String>>,
    outbox: Mutex<VecDeque<Value>>,
    /// Send nothing at all (a dead feed).
    silent: AtomicBool,
    /// Refuse every sign-in as that of a key that does not exist.
    refuse: AtomicBool,
    /// Markets whose subscription is refused.
    refused_markets: Mutex<BTreeSet<String>>,
}

fn push(inner: &StreamInner, message: &Value) {
    inner
        .outbox
        .lock()
        .expect("outbox")
        .push_back(message.clone());
}

impl FakeStream {
    pub fn start() -> Self {
        let inner = Arc::new(StreamInner {
            stop: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            requests: Mutex::default(),
            targets: Mutex::default(),
            outbox: Mutex::default(),
            silent: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
            refused_markets: Mutex::default(),
        });
        let shared = Arc::clone(&inner);
        let server = LoopbackServer::start(move |stream| serve_socket(stream, &shared));
        Self {
            url: format!("ws://{}/ws", server.address()),
            inner,
            _server: server,
        }
    }

    /// The messages clients sent, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.inner.requests.lock().expect("requests").clone()
    }

    /// The markets whose orders clients subscribed to, in order.
    pub fn followed(&self) -> Vec<String> {
        self.requests()
            .iter()
            .filter(|request| request["topic"] == "ORDER")
            .filter_map(|request| request["symbol"].as_str().map(str::to_owned))
            .collect()
    }

    /// The connections that were signed in.
    pub fn connections(&self) -> u64 {
        self.inner.connections.load(Ordering::SeqCst)
    }

    pub fn targets(&self) -> Vec<String> {
        self.inner.targets.lock().expect("targets").clone()
    }

    /// Queues a message. It is delivered once its topic (and market) is subscribed to; one with no
    /// topic is delivered at once.
    pub fn push(&self, message: &Value) {
        push(&self.inner, message);
    }

    /// Where the REST fake announces its changes.
    pub fn sink(&self) -> PushSink {
        PushSink(Arc::clone(&self.inner))
    }

    /// Closes every open connection (the client should reconnect).
    pub fn drop_connections(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// From now on, say nothing: no answer, no heartbeat.
    pub fn go_silent(&self, silent: bool) {
        self.inner.silent.store(silent, Ordering::SeqCst);
    }

    pub fn refuse_sign_in(&self, refuse: bool) {
        self.inner.refuse.store(refuse, Ordering::SeqCst);
    }

    pub fn refuse_market(&self, market: &str) {
        self.inner
            .refused_markets
            .lock()
            .expect("markets")
            .insert(market.to_owned());
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// The address a client asks for, without taking its request off the socket.
fn peek_target(stream: &TcpStream) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buffer = [0_u8; 4096];
    while Instant::now() < deadline {
        let got = stream.peek(&mut buffer).ok()?;
        let text = String::from_utf8_lossy(&buffer[..got]);
        if text.contains("\r\n\r\n") {
            return text.split(' ').nth(1).map(str::to_owned);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

/// Whether Pionex would accept this address: the key and the signature of what comes before it.
fn signed_in(target: &str) -> bool {
    let Some((path, query)) = target.split_once('?') else {
        return false;
    };
    let timestamp = parameter(query, "timestamp").and_then(|text| text.parse().ok());
    path == "/ws"
        && timestamp.is_some_and(|timestamp| {
            query
                == PionexSigner::new(API_KEY, SECRET_KEY)
                    .stream_query(timestamp)
                    .0
        })
}

fn frame(message: &Value) -> tungstenite::Message {
    tungstenite::Message::Binary(message.to_string().into_bytes().into())
}

fn serve_socket(mut stream: TcpStream, inner: &StreamInner) {
    let Some(target) = peek_target(&stream) else {
        return;
    };
    let accepted = signed_in(&target) && !inner.refuse.load(Ordering::SeqCst);
    inner.targets.lock().expect("targets").push(target);
    if !accepted {
        // Pionex answers a refused sign-in as HTTP 200 with JSON (read live).
        let _ = stream.read(&mut [0_u8; 4096]);
        let body = include_str!("fixtures/ws_unknown_key.json");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    let _ = socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(10)));
    inner.connections.fetch_add(1, Ordering::SeqCst);
    let generation = inner.generation.load(Ordering::SeqCst);
    let mut topics: BTreeSet<(String, String)> = BTreeSet::new();
    let mut last_ping = Instant::now();
    loop {
        if inner.stop.load(Ordering::SeqCst)
            || inner.generation.load(Ordering::SeqCst) != generation
        {
            let _ = socket.close(None);
            let _ = socket.flush();
            return;
        }
        let silent = inner.silent.load(Ordering::SeqCst);
        let mut answers = Vec::new();
        match socket.read() {
            Ok(tungstenite::Message::Text(text)) => {
                let request: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
                if request["op"] == "SUBSCRIBE" {
                    answers.push(subscribe(inner, &request, &mut topics));
                }
                inner.requests.lock().expect("requests").push(request);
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
        if silent {
            continue;
        }
        if last_ping.elapsed() >= Duration::from_millis(100) {
            last_ping = Instant::now();
            answers.push(json!({"op": "PING", "timestamp": SystemClock.now_ms()}));
        }
        {
            let mut outbox = inner.outbox.lock().expect("outbox");
            let due = outbox
                .iter()
                .position(|message| message["topic"].is_null() || topics.contains(&topic(message)));
            answers.extend(due.and_then(|index| outbox.remove(index)));
        }
        for answer in &answers {
            if socket.send(frame(answer)).is_err() {
                return;
            }
        }
    }
}

/// The topic and the market of a message or a subscription.
fn topic(message: &Value) -> (String, String) {
    let text = |name: &str| message[name].as_str().unwrap_or_default().to_owned();
    (text("topic"), text("symbol"))
}

fn subscribe(
    inner: &StreamInner,
    request: &Value,
    topics: &mut BTreeSet<(String, String)>,
) -> Value {
    let (name, market) = topic(request);
    let refused = |code: &str| {
        json!({"type": "ERROR", "code": code, "message": "refused",
            "timestamp": SystemClock.now_ms()})
    };
    match name.as_str() {
        "BALANCE" => {}
        "ORDER"
            if MARKETS.iter().any(|(known, _)| *known == market)
                && !inner
                    .refused_markets
                    .lock()
                    .expect("markets")
                    .contains(&market) => {}
        "ORDER" => return refused("INVALID_SYMBOL"),
        _ => return refused("INVALID_TOPIC"),
    }
    let mut answer = json!({"type": "SUBSCRIBED", "topic": name});
    if !market.is_empty() {
        answer["symbol"] = json!(market);
    }
    topics.insert((name, market));
    answer
}

/// The fake REST API and stream together, as the conformance suite drives them.
pub struct PionexExchange {
    pub rest: FakePionex,
    pub stream: FakeStream,
}

impl PionexExchange {
    pub fn start() -> Self {
        Self {
            rest: FakePionex::start(),
            stream: FakeStream::start(),
        }
    }

    /// From now on the REST fake announces every order it creates or cancels on the stream, as
    /// Pionex does. Off by default: the conformance suite announces by hand, to test the stream's
    /// own cases.
    pub fn announce_rest_changes(&self) {
        let sink = self.stream.sink();
        self.rest.with_state(|state| state.push_sink = Some(sink));
    }

    fn announce(&self, id: &str, open: bool, filled: &str) {
        let (_, number) = super::mapping::split_id(id).expect("a compound order id");
        let order = self
            .rest
            .with_state(|state| state.orders.iter().find(|o| o.id == number).cloned());
        let mut order = order.expect("a known order");
        order.open = open;
        filled.clone_into(&mut order.filled);
        self.stream.push(&order.message());
    }
}

impl crate::testing::conformance::Exchange for PionexExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Pionex
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(super::connection::account_fingerprint(API_KEY))
    }

    fn env(&self, clock: Arc<dyn Clock>) -> crate::adapter::Env {
        crate::adapter::Env::default()
            .with_clock(clock)
            .with_loopback_base_url(self.rest.url())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(Duration::from_millis(1))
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
        self.rest.with_state(|s| {
            s.orders
                .iter()
                .map(|o| super::mapping::compound_id(&o.symbol, &o.id.to_string()))
                .collect()
        })
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, announce: bool) {
        self.rest.set_order(id, status == "OPEN", filled);
        if announce {
            self.announce(id, status == "OPEN", filled);
        }
    }

    fn announce_again(&self, id: &str, status: &str, filled: &str) {
        self.announce(id, status == "OPEN", filled);
    }

    fn cancel_will_fail_because_filled(&self) {
        // The order is already filled in the fake, so "operation denied" is what it says.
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
