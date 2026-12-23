//! A stateful stand-in for Binance's spot REST API and account stream, for tests. It keeps orders
//! and trades, checks the key and the signature of every private request the way Binance does,
//! honours the requests this crate makes and replies in the shapes of the published specification.
//! Behaviour switches let a test model the failures that matter: an order accepted whose reply is
//! lost, a refusal, a rate limit, a revoked key.
//!
//! The shapes are **constructed from the specification, not captured from the live service.**

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signer::BinanceSigner;
use super::{FIELD_API_KEY, FIELD_SECRET_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "fake-binance-api-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEFGH";
pub const SECRET_KEY: &str = "fake-binance-secret-key-ZYXWVUTSRQPONMLKJIHGFEDCBA9876543210zyxwvu";
/// The account every fake belongs to.
pub const UID: i64 = 12345;
const MARKET: &str = "BTCUSDT";
const PRICE: &str = "90000.00";

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_SECRET_KEY, SECRET_KEY)
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: i64,
    pub symbol: String,
    pub client_id: String,
    pub side: String,
    pub kind: String,
    pub tif: String,
    pub price: String,
    pub stop_price: String,
    pub quantity: String,
    pub status: String,
    pub executed: String,
    pub created_ms: i64,
}

#[derive(Clone, Debug)]
pub struct FakeTrade {
    pub id: i64,
    pub order_id: i64,
    pub symbol: String,
    pub price: String,
    pub quantity: String,
    pub commission_asset: String,
    pub time_ms: i64,
}

pub struct State {
    pub orders: Vec<FakeOrder>,
    pub trades: Vec<FakeTrade>,
    next_id: i64,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the funds would be.
    pub refuse_create: bool,
    /// Answer the next N requests with 429.
    pub rate_limit_next: usize,
    /// Answer every request 401, as a revoked key would.
    pub revoked: bool,
    /// The key may read but not trade.
    pub view_only_key: bool,
    /// The key may withdraw (it should not).
    pub can_withdraw: bool,
    /// Create the next order, then answer it with this HTTP status instead of success.
    pub status_after_create: Option<u16>,
    /// Answer the next order write with this status, doing nothing.
    pub status_for_next_write: Option<u16>,
    /// Refuse every cancel as "unknown order", whatever the order is.
    pub cancel_refused: bool,
    /// How far Binance's clock is ahead of this computer's.
    pub clock_skew_ms: i64,
    /// Fees are paid in this asset.
    pub fee_asset: String,
    /// Fail the market information with this HTTP status.
    pub market_info_status: Option<u16>,
    /// Leave this field out of every trade.
    pub trade_without: Option<&'static str>,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
    /// The `timestamp` of every signed request.
    pub timestamps_seen: Vec<i64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            orders: Vec::new(),
            trades: Vec::new(),
            next_id: 0,
            drop_reply_after_create: false,
            refuse_create: false,
            rate_limit_next: 0,
            revoked: false,
            view_only_key: false,
            can_withdraw: false,
            status_after_create: None,
            status_for_next_write: None,
            cancel_refused: false,
            clock_skew_ms: 0,
            fee_asset: "BTC".to_owned(),
            market_info_status: None,
            trade_without: None,
            requests_seen: Vec::new(),
            timestamps_seen: Vec::new(),
        }
    }
}

pub struct FakeBinance {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn order_json(order: &FakeOrder) -> Value {
    let executed: Decimal = order.executed.parse().unwrap_or_default();
    let price: Decimal = PRICE.parse().unwrap_or_default();
    let open = matches!(order.status.as_str(), "NEW" | "PARTIALLY_FILLED");
    json!({
        "symbol": order.symbol, "orderId": order.id, "orderListId": -1,
        "clientOrderId": order.client_id, "price": order.price,
        "origQty": order.quantity, "executedQty": order.executed,
        "cummulativeQuoteQty": (executed * price).to_string(), "status": order.status,
        "timeInForce": order.tif, "type": order.kind, "side": order.side,
        "stopPrice": order.stop_price, "icebergQty": "0.00000000",
        "time": order.created_ms, "updateTime": order.created_ms + 1,
        "isWorking": open && !order.kind.starts_with("STOP"), "workingTime": order.created_ms,
        "origQuoteOrderQty": "0.00000000", "selfTradePreventionMode": "NONE"
    })
}

fn trade_json(trade: &FakeTrade) -> Value {
    json!({
        "symbol": trade.symbol, "id": trade.id, "orderId": trade.order_id, "orderListId": -1,
        "price": trade.price, "qty": trade.quantity, "quoteQty": "0",
        "commission": "0.00000100", "commissionAsset": trade.commission_asset,
        "time": trade.time_ms, "isBuyer": true, "isMaker": true, "isBestMatch": true
    })
}

/// What a conformance scenario calls a status, in Binance's words.
fn binance_status(status: &str, filled: &str) -> &'static str {
    match status {
        "FILLED" => "FILLED",
        "CANCELLED" | "CANCELED" => "CANCELED",
        _ if filled.parse::<Decimal>().unwrap_or_default() > Decimal::ZERO => "PARTIALLY_FILLED",
        _ => "NEW",
    }
}

impl FakeBinance {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            state
                .requests_seen
                .push(format!("{} {}", request.method, request.path()));
            if state.revoked && !is_public(request.path()) {
                return refusal(
                    401,
                    -2015,
                    "Invalid API-key, IP, or permissions for action.",
                );
            }
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                return Reply::json(
                    429,
                    json!({"code": -1003, "msg": "Too many requests; current limit is 6000 request weight per 1 minute."})
                        .to_string(),
                )
                .with_header("Retry-After", "1");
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
            let (symbol, number) = super::mapping::split_id(id).expect("a compound order id");
            let index = state
                .orders
                .iter()
                .position(|o| o.id == number && o.symbol == symbol)
                .expect("a known order");
            let before: Decimal = state.orders[index].executed.parse().unwrap_or_default();
            let after: Decimal = filled.parse().unwrap_or_default();
            state.orders[index].status = binance_status(status, filled).to_owned();
            state.orders[index].executed = filled.to_owned();
            if after > before {
                let trade_id = i64::try_from(state.trades.len()).unwrap_or(0) + 1;
                let trade = FakeTrade {
                    id: trade_id,
                    order_id: number,
                    symbol: symbol.to_owned(),
                    price: PRICE.to_owned(),
                    quantity: (after - before).to_string(),
                    commission_asset: state.fee_asset.clone(),
                    time_ms: SystemClock.now_ms() + trade_id,
                };
                state.trades.push(trade);
            }
        });
    }

    pub fn posts_to_create(&self) -> usize {
        self.with_state(|s| {
            s.requests_seen
                .iter()
                .filter(|r| r.as_str() == "POST /api/v3/order")
                .count()
        })
    }
}

fn is_public(path: &str) -> bool {
    super::signer::is_public(path)
}

fn refusal(status: u16, code: i64, msg: &str) -> Reply {
    Reply::json(status, json!({"code": code, "msg": msg}).to_string())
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

fn params(request: &RecordedRequest) -> HashMap<String, String> {
    request
        .query()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode_component(k), decode_component(v)))
        .collect()
}

/// Checks the key and the signature as Binance does: the key in the header, and the signature the
/// HMAC of everything before it.
fn authenticate(request: &RecordedRequest, state: &mut State) -> Option<Reply> {
    if request.header("x-mbx-apikey") != Some(API_KEY) {
        return Some(refusal(
            401,
            -2015,
            "Invalid API-key, IP, or permissions for action.",
        ));
    }
    let query = request.query();
    let Some((signed, signature)) = query.rsplit_once("&signature=") else {
        return Some(refusal(
            400,
            -1102,
            "Mandatory parameter 'signature' was not sent, was empty/null, or malformed.",
        ));
    };
    let signer = BinanceSigner::new(API_KEY, SECRET_KEY, Arc::new(SystemClock));
    if signer.sign(signed) != signature {
        return Some(refusal(
            400,
            -1022,
            "Signature for this request is not valid.",
        ));
    }
    if let Some(timestamp) = params(request)
        .get("timestamp")
        .and_then(|t| t.parse::<i64>().ok())
    {
        state.timestamps_seen.push(timestamp);
    }
    None
}

fn market_json() -> Value {
    json!({
        "symbol": MARKET, "status": "TRADING", "baseAsset": "BTC", "baseAssetPrecision": 8,
        "quoteAsset": "USDT", "quotePrecision": 8, "quoteAssetPrecision": 8,
        "orderTypes": ["LIMIT", "LIMIT_MAKER", "MARKET", "STOP_LOSS_LIMIT", "TAKE_PROFIT_LIMIT"],
        "isSpotTradingAllowed": true, "isMarginTradingAllowed": false,
        "quoteOrderQtyMarketAllowed": true,
        "filters": [
            {"filterType": "PRICE_FILTER", "minPrice": "0.01000000", "maxPrice": "1000000.00000000", "tickSize": "0.01000000"},
            {"filterType": "LOT_SIZE", "minQty": "0.00001000", "maxQty": "9000.00000000", "stepSize": "0.00001000"},
            {"filterType": "NOTIONAL", "minNotional": "5.00000000", "applyMinToMarket": true, "maxNotional": "9000000.00000000", "applyMaxToMarket": false, "avgPriceMins": 5}
        ]
    })
}

fn route(state: &mut State, request: &RecordedRequest) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    if !is_public(path)
        && let Some(refused) = authenticate(request, state)
    {
        return refused;
    }
    let query = params(request);
    match (method, path) {
        ("GET", "/api/v3/time") => Reply::json(
            200,
            json!({"serverTime": SystemClock.now_ms() + state.clock_skew_ms}).to_string(),
        ),
        ("GET", "/sapi/v1/account/apiRestrictions") => Reply::json(
            200,
            json!({
                "ipRestrict": true, "createTime": 1_700_000_000_000_i64,
                "enableReading": true, "enableWithdrawals": state.can_withdraw,
                "enableInternalTransfer": false, "permitsUniversalTransfer": false,
                "enableVanillaOptions": false, "enableFutures": false, "enableMargin": false,
                "enableSpotAndMarginTrading": !state.view_only_key,
                "tradingAuthorityExpirationTime": 0
            })
            .to_string(),
        ),
        ("GET", "/api/v3/account") => Reply::json(
            200,
            json!({
                "makerCommission": 15, "takerCommission": 15, "buyerCommission": 0,
                "sellerCommission": 0,
                "commissionRates": {"maker": "0.00150000", "taker": "0.00150000",
                    "buyer": "0.00000000", "seller": "0.00000000"},
                "canTrade": true, "canWithdraw": false, "canDeposit": true,
                "updateTime": 1_700_000_000_000_i64, "accountType": "SPOT", "uid": UID,
                "balances": [
                    {"asset": "USDT", "free": "10000.00000000", "locked": "0.00000000"},
                    {"asset": "BTC", "free": "0.50000000", "locked": "0.10000000"}
                ],
                "permissions": ["SPOT"]
            })
            .to_string(),
        ),
        ("GET", "/api/v3/exchangeInfo") if state.market_info_status.is_some() => {
            let status = state.market_info_status.unwrap_or(500);
            let code = if status == 400 { -1121 } else { -1000 };
            refusal(status, code, "Invalid symbol.")
        }
        ("GET", "/api/v3/exchangeInfo") => {
            let symbols = match query.get("symbol") {
                Some(symbol) if symbol != MARKET => Vec::new(),
                _ => vec![market_json()],
            };
            Reply::json(
                200,
                json!({"timezone": "UTC", "serverTime": 1, "symbols": symbols}).to_string(),
            )
        }
        ("GET", "/api/v3/ticker/bookTicker") => Reply::json(
            200,
            json!({"symbol": MARKET, "bidPrice": "89999.50", "bidQty": "1.00000000",
                "askPrice": "90000.50", "askQty": "1.00000000"})
            .to_string(),
        ),
        ("POST" | "DELETE", "/api/v3/order") if state.status_for_next_write.is_some() => {
            let status = state.status_for_next_write.take().unwrap_or(500);
            refusal(
                status,
                -1007,
                "Timeout waiting for response from backend server.",
            )
        }
        ("POST", "/api/v3/order/test") => {
            let quantity = query.get("quantity").cloned().unwrap_or_default();
            let price: Decimal = query
                .get("price")
                .and_then(|p| p.parse().ok())
                .unwrap_or(Decimal::ONE);
            if (price * Decimal::from(100)).fract() != Decimal::ZERO {
                refusal(400, -1013, "Filter failure: PRICE_FILTER")
            } else if quantity == "99999" {
                refusal(
                    400,
                    -2010,
                    "Account has insufficient balance for requested action.",
                )
            } else {
                Reply::json(200, "{}")
            }
        }
        ("POST", "/api/v3/order") => {
            let client_id = query.get("newClientOrderId").cloned().unwrap_or_default();
            if state.refuse_create {
                state.refuse_create = false;
                return refusal(
                    400,
                    -2010,
                    "Account has insufficient balance for requested action.",
                );
            }
            if state.orders.iter().any(|o| {
                o.client_id == client_id && matches!(o.status.as_str(), "NEW" | "PARTIALLY_FILLED")
            }) {
                return refusal(400, -2010, "Duplicate order sent.");
            }
            state.next_id += 1;
            let get = |key: &str, default: &str| {
                query
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| default.to_owned())
            };
            let order = FakeOrder {
                id: state.next_id,
                symbol: get("symbol", MARKET),
                client_id,
                side: get("side", "BUY"),
                kind: get("type", "LIMIT"),
                tif: get("timeInForce", "GTC"),
                price: get("price", "0.00000000"),
                stop_price: get("stopPrice", "0.00000000"),
                quantity: get("quantity", "0.00000000"),
                status: "NEW".to_owned(),
                executed: "0".to_owned(),
                created_ms: SystemClock.now_ms(),
            };
            let reply = json!({"symbol": order.symbol, "orderId": order.id, "orderListId": -1,
                "clientOrderId": order.client_id, "transactTime": order.created_ms});
            state.orders.push(order);
            if let Some(status) = state.status_after_create.take() {
                refusal(
                    status,
                    -1007,
                    "Timeout waiting for response from backend server.",
                )
            } else if state.drop_reply_after_create {
                state.drop_reply_after_create = false;
                Reply::Drop
            } else {
                Reply::json(200, reply.to_string())
            }
        }
        ("DELETE", "/api/v3/order") => {
            let number: i64 = query
                .get("orderId")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let symbol = query.get("symbol").cloned().unwrap_or_default();
            let cancelled = (!state.cancel_refused)
                .then(|| {
                    state.orders.iter_mut().find(|o| {
                        o.id == number
                            && o.symbol == symbol
                            && matches!(o.status.as_str(), "NEW" | "PARTIALLY_FILLED")
                    })
                })
                .flatten();
            match cancelled {
                Some(order) => {
                    order.status = "CANCELED".to_owned();
                    Reply::json(200, order_json(order).to_string())
                }
                None => refusal(400, -2011, "Unknown order sent."),
            }
        }
        ("GET", "/api/v3/order") => {
            let symbol = query.get("symbol").cloned().unwrap_or_default();
            let found = state.orders.iter().find(|o| {
                o.symbol == symbol
                    && (query.get("orderId").and_then(|n| n.parse::<i64>().ok()) == Some(o.id)
                        || query.get("origClientOrderId") == Some(&o.client_id))
            });
            match found {
                Some(order) => Reply::json(200, order_json(order).to_string()),
                None => refusal(400, -2013, "Order does not exist."),
            }
        }
        ("GET", "/api/v3/openOrders") => {
            let open: Vec<Value> = state
                .orders
                .iter()
                .filter(|o| matches!(o.status.as_str(), "NEW" | "PARTIALLY_FILLED"))
                .map(order_json)
                .collect();
            Reply::json(200, Value::Array(open).to_string())
        }
        ("GET", "/api/v3/allOrders") => {
            let symbol = query.get("symbol").cloned().unwrap_or_default();
            let all: Vec<Value> = state
                .orders
                .iter()
                .filter(|o| o.symbol == symbol)
                .map(order_json)
                .collect();
            Reply::json(200, Value::Array(all).to_string())
        }
        ("GET", "/api/v3/myTrades") => {
            let symbol = query.get("symbol").cloned().unwrap_or_default();
            let order = query.get("orderId").and_then(|n| n.parse::<i64>().ok());
            let number = |key: &str| query.get(key).and_then(|n| n.parse::<i64>().ok());
            let from = number("fromId");
            let limit = number("limit").map_or(500, |n| n.clamp(1, 1000)) as usize;
            let mut found: Vec<&FakeTrade> = state
                .trades
                .iter()
                .filter(|t| t.symbol == symbol && order.is_none_or(|n| n == t.order_id))
                .filter(|t| from.is_none_or(|n| t.id >= n))
                .collect();
            // Oldest first either way: from a trade number on, or else the latest ones.
            found.sort_by_key(|t| t.id);
            match from {
                Some(_) => found.truncate(limit),
                None => drop(found.drain(..found.len().saturating_sub(limit))),
            }
            let trades: Vec<Value> = found
                .into_iter()
                .map(|trade| {
                    let mut json = trade_json(trade);
                    if let (Some(field), Some(row)) = (state.trade_without, json.as_object_mut()) {
                        row.remove(field);
                    }
                    json
                })
                .collect();
            Reply::json(200, Value::Array(trades).to_string())
        }
        _ => refusal(404, -1000, "no such route"),
    }
}

// ---- The account stream --------------------------------------------------------------------------

use std::collections::VecDeque;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

/// A fake of Binance's WebSocket API: accepts connections, checks each `subscribe` request's key and
/// signature, answers it, then relays whatever a test pushes and pings as the real server does.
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
    /// Send nothing at all (a dead feed).
    silent: AtomicBool,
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
            url: format!("ws://{address}"),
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

    /// Queues an event for every open connection, as the server would wrap it.
    pub fn push(&self, event: &Value) {
        let message = json!({"subscriptionId": 0, "event": event});
        self.inner
            .outbox
            .lock()
            .expect("outbox")
            .push_back(message.to_string());
    }

    /// Queues a raw message.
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

    /// From now on, say nothing: no answer, no pings.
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

fn subscription_is_valid(request: &Value) -> bool {
    let params = &request["params"];
    let (Some(key), Some(timestamp), Some(signature)) = (
        params["apiKey"].as_str(),
        params["timestamp"].as_i64(),
        params["signature"].as_str(),
    ) else {
        return false;
    };
    let recv = params["recvWindow"].as_i64().unwrap_or(0);
    let payload = format!("apiKey={key}&recvWindow={recv}&timestamp={timestamp}");
    key == API_KEY
        && BinanceSigner::new(API_KEY, SECRET_KEY, Arc::new(SystemClock)).sign(&payload)
            == signature
}

fn serve_socket(stream: std::net::TcpStream, inner: &StreamInner) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(20)));
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    inner.connections.fetch_add(1, Ordering::SeqCst);
    let generation = inner.generation.load(Ordering::SeqCst);
    let mut subscribed = false;
    let mut last_ping = std::time::Instant::now();
    loop {
        if inner.stop.load(Ordering::SeqCst)
            || inner.generation.load(Ordering::SeqCst) != generation
        {
            let _ = socket.close(None);
            let _ = socket.flush();
            return;
        }
        match socket.read() {
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(request) = serde_json::from_str::<Value>(text.as_str()) {
                    inner
                        .requests
                        .lock()
                        .expect("requests")
                        .push(request.clone());
                    if inner.silent.load(Ordering::SeqCst) {
                        continue;
                    }
                    if request["method"] == "userDataStream.subscribe.signature" {
                        let reply = if subscription_is_valid(&request) {
                            subscribed = true;
                            json!({"id": request["id"], "status": 200,
                                "result": {"subscriptionId": 0}})
                        } else {
                            json!({"id": request["id"], "status": 401,
                                "error": {"code": -2015, "msg": "Invalid API-key, IP, or permissions for action."}})
                        };
                        let _ = socket.send(tungstenite::Message::text(reply.to_string()));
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
        if subscribed
            && !inner.silent.load(Ordering::SeqCst)
            && last_ping.elapsed() >= std::time::Duration::from_millis(150)
        {
            // The real server pings every 20 seconds; a test does not wait that long.
            last_ping = std::time::Instant::now();
            if socket
                .send(tungstenite::Message::Ping(Vec::new().into()))
                .is_err()
            {
                return;
            }
        }
        if subscribed && !inner.silent.load(Ordering::SeqCst) {
            let next = inner.outbox.lock().expect("outbox").pop_front();
            if let Some(text) = next
                && socket.send(tungstenite::Message::text(text)).is_err()
            {
                return;
            }
        }
    }
}

/// One `executionReport` in the shape of the published user data stream document.
pub fn execution_report(
    symbol: &str,
    order_id: i64,
    client_id: &str,
    status: &str,
    filled: &str,
) -> Value {
    let executed: Decimal = filled.parse().unwrap_or_default();
    let price: Decimal = PRICE.parse().unwrap_or_default();
    let exec = match status {
        "CANCELED" => "CANCELED",
        "NEW" => "NEW",
        _ => "TRADE",
    };
    json!({
        "e": "executionReport", "E": SystemClock.now_ms(), "s": symbol, "c": client_id,
        "S": "BUY", "o": "LIMIT", "f": "GTC", "q": "0.00100000", "p": PRICE,
        "P": "0.00000000", "F": "0.00000000", "g": -1, "C": "", "x": exec, "X": status,
        "r": "NONE", "i": order_id, "l": "0.00000000", "z": filled, "L": "0.00000000",
        "n": "0", "N": null, "T": SystemClock.now_ms(), "t": -1, "I": 1, "w": status == "NEW",
        "m": false, "M": false, "O": SystemClock.now_ms(), "Z": (executed * price).to_string(),
        "Y": "0.00000000", "Q": "0.00000000"
    })
}

/// The fake REST API and stream together, as the conformance suite drives them.
pub struct BinanceExchange {
    pub rest: FakeBinance,
    pub stream: FakeStream,
}

impl BinanceExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeBinance::start(),
            stream: FakeStream::start(),
        }
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let (symbol, number) = super::mapping::split_id(id).expect("a compound order id");
        let client_id = self.rest.with_state(|s| {
            s.orders
                .iter()
                .find(|o| o.id == number)
                .map(|o| o.client_id.clone())
                .unwrap_or_default()
        });
        self.stream.push(&execution_report(
            symbol,
            number,
            &client_id,
            binance_status(status, filled),
            filled,
        ));
    }
}

impl crate::testing::conformance::Exchange for BinanceExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Binance
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(UID.to_string())
    }

    fn env(&self, clock: Arc<dyn crate::adapter::Clock>) -> crate::adapter::Env {
        crate::adapter::Env::default()
            .with_clock(clock)
            .with_loopback_base_url(self.rest.url())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(std::time::Duration::from_millis(2))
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
                .map(|o| super::mapping::compound_id(&o.symbol, o.id))
                .collect()
        })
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
        // The order is already filled in the fake, so Binance's "unknown order" is what it says.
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
