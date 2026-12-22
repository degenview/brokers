//! A stateful stand-in for BingX's spot REST API and user-data stream, for tests. It keeps orders
//! and trades, checks the key, the timestamp and the signature of every private request the way
//! BingX documents it (the parameters sorted, signed as text, `signature` last), honours the
//! requests this crate makes and replies in the shapes of BingX's documentation. Behaviour switches
//! let a test model the failures that matter: an order accepted whose reply is lost, a refusal, a
//! rate limit, a revoked key, a clock that is off.
//!
//! The shapes are **constructed from the documentation, not captured from the live service** (the
//! public market answers and the error envelopes are, see `fixtures/`); nothing that needs a real
//! key was ever read.

use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signer::BingxSigner;
use super::{FIELD_API_KEY, FIELD_SECRET_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "fakeBingxKey0123456789";
pub const SECRET_KEY: &str = "fakeBingxSecret-ZYXWVUTSRQPONMLKJIHGFEDCBA9876543210";
/// The account every fake belongs to.
pub const UID: &str = "1797949790285";
/// The first order number: past 2^53, as BingX's are.
const FIRST_ORDER: i64 = 1_797_949_790_285_000_000;
const MARKET: &str = "BTC-USDT";
const PRICE: &str = "90000.00";
/// How far BingX's window reaches back from its own time.
const WINDOW_MS: i64 = 5000;

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_SECRET_KEY, SECRET_KEY)
}

/// The listen keys the REST fake has handed out, which the stream fake accepts.
pub type KeyRing = Arc<Mutex<HashSet<String>>>;

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: i64,
    pub symbol: String,
    /// The `clientOrderId` as BingX has it (underscores, no dashes).
    pub client: String,
    pub side: String,
    pub kind: String,
    pub price: String,
    pub quantity: String,
    /// The amount to spend of a market buy.
    pub quote_quantity: String,
    pub status: String,
    pub executed: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl FakeOrder {
    fn is_open(&self) -> bool {
        matches!(self.status.as_str(), "NEW" | "PARTIALLY_FILLED" | "PENDING")
    }
}

#[derive(Clone, Debug)]
pub struct FakeTrade {
    pub id: i64,
    pub order_id: i64,
    pub symbol: String,
    pub price: String,
    pub quantity: String,
    pub fee_asset: String,
    pub time_ms: i64,
}

/// Where the REST fake announces what it changes: the fake stream's queue. BingX pushes an
/// `executionReport` for every change of an order, whatever caused it (a REST call included).
pub struct PushSink(Arc<StreamInner>);

impl PushSink {
    fn announce(&self, order: &FakeOrder) {
        push_message(&self.0, &report(order, &order.status, &order.executed));
    }
}

pub struct State {
    pub orders: Vec<FakeOrder>,
    pub trades: Vec<FakeTrade>,
    next_id: i64,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the funds would be.
    pub refuse_create: bool,
    /// Answer the next N requests with the rate-limit code.
    pub rate_limit_next: usize,
    /// Answer every private request as a revoked key would.
    pub revoked: bool,
    /// The key may read but not trade.
    pub view_only_key: bool,
    /// The key may withdraw (it should not).
    pub can_withdraw: bool,
    /// The key's permissions cannot be read: neither endpoint answers as documented.
    pub permissions_unreadable: bool,
    /// Only `apiPermissions` is not answered as documented; `apiRestrictions` is.
    pub permissions_endpoint_missing: bool,
    /// Create the next order, then answer it with this HTTP status instead of success.
    pub status_after_create: Option<u16>,
    /// Answer the next order write with this status, doing nothing.
    pub status_for_next_write: Option<u16>,
    /// Refuse every cancel as "order does not exist", whatever the order is.
    pub cancel_refused: bool,
    /// Announce each order the REST calls create or cancel on the fake stream, as BingX does. Set
    /// by [`BingxExchange::announce_rest_changes`].
    pub push_sink: Option<PushSink>,
    /// How far BingX's clock is ahead of this computer's.
    pub clock_skew_ms: i64,
    /// Refuse a timestamp outside the window, as BingX does. Off by default: the conformance suite
    /// drives the connection with a clock it moves by hand, which BingX's own clock does not follow.
    pub enforce_window: bool,
    /// Serve the market list and the prices as BingX's live service answered them (the files in
    /// `fixtures/`): BTC-USDT with its real rules, other markets unknown.
    pub live_market_data: bool,
    /// Answer these paths with a success that carries no list at all.
    pub omit_lists: Vec<String>,
    /// Fees are paid in this asset.
    pub fee_asset: String,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
    /// The `timestamp` of every signed request.
    pub timestamps_seen: Vec<i64>,
    /// The listen keys extended with a `PUT`.
    pub keys_extended: Vec<String>,
    /// How many listen keys were asked for.
    pub keys_made: usize,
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
            permissions_unreadable: false,
            permissions_endpoint_missing: false,
            status_after_create: None,
            status_for_next_write: None,
            cancel_refused: false,
            push_sink: None,
            clock_skew_ms: 0,
            enforce_window: false,
            live_market_data: false,
            omit_lists: Vec::new(),
            fee_asset: "BTC".to_owned(),
            requests_seen: Vec::new(),
            timestamps_seen: Vec::new(),
            keys_extended: Vec::new(),
            keys_made: 0,
        }
    }
}

pub struct FakeBingx {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn order_json(order: &FakeOrder) -> Value {
    let executed: Decimal = order.executed.parse().unwrap_or_default();
    let price: Decimal = order.price.parse().unwrap_or_default();
    json!({
        "symbol": order.symbol, "orderId": order.id, "price": order.price,
        "origQty": order.quantity, "executedQty": order.executed,
        "cummulativeQuoteQty": (executed * price).to_string(), "status": order.status,
        "type": order.kind, "side": order.side, "time": order.created_ms,
        "updateTime": order.updated_ms, "origQuoteOrderQty": order.quote_quantity,
        "fee": "0", "feeAsset": "USDT", "clientOrderId": order.client, "stopPrice": "0"
    })
}

fn trade_json(trade: &FakeTrade, orders: &[FakeOrder]) -> Value {
    let order = orders.iter().find(|o| o.id == trade.order_id);
    let buyer = order.is_some_and(|o| o.side == "BUY");
    let price: Decimal = trade.price.parse().unwrap_or_default();
    let quantity: Decimal = trade.quantity.parse().unwrap_or_default();
    json!({
        "symbol": trade.symbol, "id": trade.id, "orderId": trade.order_id, "price": trade.price,
        "qty": trade.quantity, "quoteQty": (price * quantity).to_string(),
        "commission": "-0.000001", "commissionAsset": trade.fee_asset, "time": trade.time_ms,
        "isBuyer": buyer, "isMaker": true
    })
}

/// What a conformance scenario calls a status, in BingX's words.
fn bingx_status(status: &str, filled: &str) -> &'static str {
    match status {
        "FILLED" | "Filled" => "FILLED",
        "CANCELLED" | "CANCELED" | "Cancelled" => "CANCELED",
        _ if filled.parse::<Decimal>().unwrap_or_default() > Decimal::ZERO => "PARTIALLY_FILLED",
        _ => "NEW",
    }
}

impl FakeBingx {
    pub fn start() -> Self {
        Self::start_with(KeyRing::default())
    }

    pub fn start_with(keys: KeyRing) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            state
                .requests_seen
                .push(format!("{} {}", request.method, request.path()));
            let public = super::signer::is_public(request.path());
            if state.revoked && !public {
                // As BingX answered a key it does not know (read live, 2026-12-22): the listen-key
                // endpoints with a bare 404, everything else with code 100413 in a 200.
                if request.path() == super::signer::LISTEN_KEY_PATH {
                    return Reply::json(404, "");
                }
                return refusal(
                    100_413,
                    "Incorrect apiKey, please check your valid api key in https://bingx.com/en/account/api",
                );
            }
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                return refusal(
                    100_410,
                    "Rate limit exceeded. Please retry after 1797949790285 (in 1s).",
                );
            }
            route(&mut state, request, &keys)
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
            let number: i64 = number.parse().expect("a numeric order id");
            let index = state
                .orders
                .iter()
                .position(|o| o.id == number && o.symbol == symbol)
                .expect("a known order");
            let before: Decimal = state.orders[index].executed.parse().unwrap_or_default();
            let after: Decimal = filled.parse().unwrap_or_default();
            state.orders[index].status = bingx_status(status, filled).to_owned();
            state.orders[index].executed = filled.to_owned();
            state.orders[index].updated_ms = SystemClock.now_ms();
            if after > before {
                let trade_id = i64::try_from(state.trades.len()).unwrap_or(0) + 1;
                let trade = FakeTrade {
                    id: trade_id,
                    order_id: number,
                    symbol: symbol.to_owned(),
                    price: PRICE.to_owned(),
                    quantity: (after - before).to_string(),
                    fee_asset: state.fee_asset.clone(),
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
                .filter(|r| r.as_str() == "POST /openApi/spot/v1/trade/order")
                .count()
        })
    }
}

/// BingX's envelope for a refusal: HTTP 200 and a code.
fn refusal(code: i64, msg: &str) -> Reply {
    Reply::json(
        200,
        json!({"code": code, "msg": msg, "timestamp": SystemClock.now_ms()}).to_string(),
    )
}

fn success(data: &Value) -> Reply {
    Reply::json(
        200,
        json!({"code": 0, "msg": "", "data": data, "timestamp": SystemClock.now_ms()}).to_string(),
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

/// The parameters of a request in the order they were sent: those of the query, then those of a
/// form body.
fn parameters(request: &RecordedRequest) -> Vec<(String, String)> {
    request
        .query()
        .split('&')
        .chain(request.body.split('&'))
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode_component(k), decode_component(v)))
        .collect()
}

/// Checks the key, the order of the parameters, the timestamp window and the signature as BingX
/// documents them: the signature is the HMAC of the parameters sorted by name and joined as
/// `name=value`, and comes last.
fn authenticate(
    request: &RecordedRequest,
    state: &mut State,
    params: &[(String, String)],
) -> Option<Reply> {
    if request.header("x-bx-apikey") != Some(API_KEY) {
        return Some(refusal(
            100_413,
            "Incorrect apiKey, please check your valid api key in https://bingx.com/en/account/api",
        ));
    }
    let Some(position) = params.iter().position(|(name, _)| name == "signature") else {
        return Some(refusal(100_412, "Missing signature."));
    };
    let signed: Vec<&(String, String)> = params.iter().filter(|(n, _)| n != "signature").collect();
    if position + 1 != params.len() || signed.windows(2).any(|pair| pair[0].0 > pair[1].0) {
        return Some(refusal(
            100_001,
            "Signature verification failed: the parameters must be sorted and the signature last.",
        ));
    }
    let timestamp: i64 = signed
        .iter()
        .find(|(name, _)| name == "timestamp")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let server_now = SystemClock.now_ms() + state.clock_skew_ms;
    if state.enforce_window && (timestamp < server_now - WINDOW_MS || timestamp > server_now + 1000)
    {
        return Some(refusal(
            100_421,
            &format!("Invalid or expired timestamp (serverTime: {server_now})"),
        ));
    }
    let text = signed
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    let expected = BingxSigner::new(API_KEY, SECRET_KEY).sign(&text);
    if params[position].1 != expected {
        return Some(refusal(100_001, "Signature verification failed."));
    }
    state.timestamps_seen.push(timestamp);
    None
}

fn market_row() -> Value {
    json!({
        "symbol": MARKET, "minQty": 0.0001, "maxQty": 100, "minNotional": 5,
        "maxNotional": 4_000_000, "maxMarketNotional": 4_000_000, "status": 1, "tickSize": 0.01,
        "stepSize": 1e-06, "apiStateSell": true, "apiStateBuy": true, "timeOnline": 0,
        "offTime": 0, "maintainTime": 0, "displayName": MARKET
    })
}

fn balances_json(state: &State) -> Value {
    let held: Decimal = state
        .orders
        .iter()
        .filter(|o| o.is_open() && o.side == "BUY")
        .map(|o| {
            o.price.parse::<Decimal>().unwrap_or_default()
                * o.quantity.parse::<Decimal>().unwrap_or_default()
        })
        .sum();
    json!({"balances": [
        {"asset": "USDT", "free": (Decimal::from(10_000) - held).to_string(), "locked": held.to_string()},
        {"asset": "BTC", "free": "0.5", "locked": "0.1"}
    ]})
}

/// The methods an endpoint answers, as BingX does (read live, 2026-12-22: a wrong method is code
/// 100400 in a 200, before the key is looked at).
fn methods(path: &str) -> Option<&'static [&'static str]> {
    Some(match path {
        "/openApi/spot/v1/trade/order" | "/openApi/spot/v1/trade/cancel" => &["POST"],
        "/openApi/user/auth/userDataStream" => &["POST", "PUT", "DELETE"],
        "/openApi/spot/v1/common/symbols"
        | "/openApi/spot/v1/ticker/24hr"
        | "/openApi/spot/v1/ticker/bookTicker"
        | "/openApi/spot/v1/trade/query"
        | "/openApi/spot/v1/trade/openOrders"
        | "/openApi/spot/v1/trade/historyOrders"
        | "/openApi/spot/v1/trade/myTrades"
        | "/openApi/spot/v1/user/commissionRate"
        | "/openApi/spot/v1/account/balance"
        | "/openApi/account/v1/uid"
        | "/openApi/v1/account/apiPermissions"
        | "/openApi/v1/account/apiRestrictions"
        | "/openApi/swap/v2/server/time" => &["GET"],
        _ => return None,
    })
}

fn value_of<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn matches_filters(order: &FakeOrder, params: &[(String, String)]) -> bool {
    value_of(params, "symbol").is_none_or(|s| s == order.symbol)
        && value_of(params, "orderId").is_none_or(|n| n == order.id.to_string())
        && value_of(params, "clientOrderId").is_none_or(|n| n == order.client)
}

fn route(state: &mut State, request: &RecordedRequest, keys: &KeyRing) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    let Some(allowed) = methods(path) else {
        return refusal(
            100_400,
            "Endpoint does not exist. Please refer to the API docs at https://developers.bingx.com/api-docs.",
        );
    };
    if !allowed.contains(&method) {
        return refusal(
            100_400,
            &format!(
                "Please use the correct request method. The request method for this endpoint is {}",
                allowed.join("|")
            ),
        );
    }
    let params = parameters(request);
    let signed_path = !super::signer::is_public(path) && path != super::signer::LISTEN_KEY_PATH;
    if signed_path && let Some(refused) = authenticate(request, state, &params) {
        return refused;
    }
    if path == super::signer::LISTEN_KEY_PATH {
        return listen_key(state, request, &params, keys);
    }
    if method == "POST"
        && let Some(status) = state.status_for_next_write.take()
    {
        return Reply::json(status, "");
    }
    if method == "GET" && state.omit_lists.iter().any(|omitted| omitted == path) {
        return success(&json!({}));
    }
    match (method, path) {
        ("GET", "/openApi/swap/v2/server/time") => {
            success(&json!({"serverTime": SystemClock.now_ms() + state.clock_skew_ms}))
        }
        ("GET", "/openApi/account/v1/uid") => success(&json!({"uid": UID})),
        // The key's rights come as an object at the root, with no envelope.
        ("GET", "/openApi/v1/account/apiPermissions") => {
            if state.permissions_unreadable || state.permissions_endpoint_missing {
                return refusal(100_400, "Endpoint is not available.");
            }
            let mut permissions = vec![2];
            if !state.view_only_key {
                permissions.push(1);
            }
            if state.can_withdraw {
                permissions.push(5);
            }
            Reply::json(
                200,
                json!({"apiKey": API_KEY, "permissions": permissions, "ipAddresses": [],
                    "note": "fake"})
                .to_string(),
            )
        }
        ("GET", "/openApi/v1/account/apiRestrictions") => {
            if state.permissions_unreadable {
                return refusal(100_400, "Endpoint is not available.");
            }
            Reply::json(
                200,
                json!({"ipRestrict": false, "createTime": 1, "enableReading": true,
                    "enableSpotAndMarginTrading": !state.view_only_key,
                    "enableWithdrawals": state.can_withdraw, "enableInternalTransfer": false,
                    "enableFutures": false, "permitsUniversalTransfer": false})
                .to_string(),
            )
        }
        ("GET", "/openApi/spot/v1/account/balance") => success(&balances_json(state)),
        ("GET", "/openApi/spot/v1/user/commissionRate") => success(&json!({
            "symbol": value_of(&params, "symbol").unwrap_or(MARKET),
            "makerCommissionRate": "0.0008", "takerCommissionRate": "0.001"})),
        ("GET", "/openApi/spot/v1/common/symbols") if state.live_market_data => Reply::json(
            200,
            match value_of(&params, "symbol") {
                None => include_str!("fixtures/symbols_selection.json"),
                Some(MARKET) => include_str!("fixtures/symbols_btcusdt.json"),
                Some(_) => include_str!("fixtures/symbols_unknown.json"),
            },
        ),
        ("GET", "/openApi/spot/v1/ticker/24hr") if state.live_market_data => Reply::json(
            200,
            match value_of(&params, "symbol") {
                Some(MARKET) => include_str!("fixtures/ticker24hr_btcusdt.json"),
                _ => include_str!("fixtures/ticker24hr_unknown.json"),
            },
        ),
        // An unknown symbol is `"symbols": null`, not an error (read live).
        ("GET", "/openApi/spot/v1/common/symbols") => success(&json!({
        "symbols": match value_of(&params, "symbol") {
            Some(symbol) if symbol != MARKET => Value::Null,
            _ => json!([market_row()]),
        }})),
        ("GET", "/openApi/spot/v1/ticker/24hr") => match value_of(&params, "symbol") {
            Some(symbol) if symbol != MARKET => refusal(100_204, "symbol is not found."),
            _ => success(&json!([{
                "symbol": MARKET, "lastPrice": 90000.0, "bidPrice": 89999.5, "askPrice": 90000.5,
                "openPrice": 89000.0, "volume": 100.0}])),
        },
        ("POST", "/openApi/spot/v1/trade/order") => create(state, &params),
        ("POST", "/openApi/spot/v1/trade/cancel") => cancel(state, &params),
        ("GET", "/openApi/spot/v1/trade/query") => {
            let found = state.orders.iter().find(|o| {
                matches_filters(o, &params) && value_of(&params, "symbol") == Some(&o.symbol)
            });
            match found {
                Some(order) => success(&order_json(order)),
                None => refusal(100_404, "Order not exist"),
            }
        }
        ("GET", "/openApi/spot/v1/trade/openOrders") => {
            let mut items: Vec<&FakeOrder> = state
                .orders
                .iter()
                .filter(|o| matches_filters(o, &params) && o.is_open())
                .collect();
            items.sort_by_key(|o| o.id);
            success(&json!({"orders": items.into_iter().map(order_json).collect::<Vec<_>>()}))
        }
        ("GET", "/openApi/spot/v1/trade/historyOrders") => history(state, &params),
        ("GET", "/openApi/spot/v1/trade/myTrades") => {
            let Some(symbol) = value_of(&params, "symbol") else {
                return refusal(100_400, "symbol is required");
            };
            let limit: usize = value_of(&params, "limit")
                .and_then(|l| l.parse().ok())
                .unwrap_or(500)
                .clamp(1, 1000);
            let mut items: Vec<&FakeTrade> = state
                .trades
                .iter()
                .filter(|t| {
                    t.symbol == symbol
                        && value_of(&params, "orderId").is_none_or(|n| n == t.order_id.to_string())
                })
                .collect();
            items.sort_by_key(|t| std::cmp::Reverse(t.id));
            items.truncate(limit);
            let rows: Vec<Value> = items
                .into_iter()
                .map(|t| trade_json(t, &state.orders))
                .collect();
            success(&json!({"fills": rows}))
        }
        _ => Reply::json(404, "{}"),
    }
}

fn listen_key(
    state: &mut State,
    request: &RecordedRequest,
    params: &[(String, String)],
    keys: &KeyRing,
) -> Reply {
    if request.header("x-bx-apikey") != Some(API_KEY) {
        return Reply::json(404, "");
    }
    match request.method.as_str() {
        "POST" => {
            state.keys_made += 1;
            let key = format!("fakeListenKey{:04}{}", state.keys_made, "x".repeat(24));
            keys.lock().expect("keys").insert(key.clone());
            Reply::json(200, json!({"listenKey": key}).to_string())
        }
        "PUT" => match value_of(params, "listenKey") {
            Some(key) if keys.lock().expect("keys").contains(key) => {
                state.keys_extended.push(key.to_owned());
                Reply::json(200, "{}")
            }
            _ => Reply::json(404, ""),
        },
        _ => Reply::json(200, "{}"),
    }
}

/// Whether `value` is a multiple of `step`.
fn on_step(value: &str, step: &str) -> bool {
    let (Ok(value), Ok(step)) = (value.parse::<Decimal>(), step.parse::<Decimal>()) else {
        return false;
    };
    step > Decimal::ZERO && (value % step).is_zero()
}

fn create(state: &mut State, params: &[(String, String)]) -> Reply {
    let text = |key: &str| value_of(params, key).unwrap_or_default().to_owned();
    if state.view_only_key {
        return refusal(
            100_004,
            "Permission denied as the API key was created without the permission",
        );
    }
    if state.refuse_create {
        state.refuse_create = false;
        return refusal(100_202, "Insufficient balance");
    }
    let client = text("newClientOrderId");
    if !client.is_empty()
        && !(client.len() <= 40
            && client
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        return refusal(100_400, "newClientOrderId is invalid");
    }
    let kind = text("type");
    match kind.as_str() {
        "LIMIT" => {
            if !on_step(&text("price"), "0.01") {
                return refusal(100_400, "The price has too many decimals");
            }
            if !on_step(&text("quantity"), "0.000001") {
                return refusal(100_400, "The quantity has too many decimals");
            }
            if text("timeInForce").is_empty() {
                return refusal(100_400, "timeInForce is required for a LIMIT order");
            }
        }
        "MARKET" => {
            let needs = if text("side") == "BUY" {
                "quoteOrderQty"
            } else {
                "quantity"
            };
            if text(needs).is_empty() {
                return refusal(100_400, &format!("{needs} is required"));
            }
        }
        _ => return refusal(100_400, "type is invalid"),
    }
    state.next_id += 1;
    let now = SystemClock.now_ms();
    let order = FakeOrder {
        id: FIRST_ORDER + state.next_id,
        symbol: text("symbol"),
        client,
        side: text("side"),
        kind,
        price: if text("price").is_empty() {
            "0".to_owned()
        } else {
            text("price")
        },
        quantity: if text("quantity").is_empty() {
            "0".to_owned()
        } else {
            text("quantity")
        },
        quote_quantity: if text("quoteOrderQty").is_empty() {
            "0".to_owned()
        } else {
            text("quoteOrderQty")
        },
        status: "NEW".to_owned(),
        executed: "0".to_owned(),
        created_ms: now,
        updated_ms: now,
    };
    let reply = json!({
        "symbol": order.symbol, "orderId": order.id, "transactTime": now, "price": order.price,
        "origQty": order.quantity, "executedQty": "0", "cummulativeQuoteQty": "0",
        "status": order.status, "type": order.kind, "side": order.side,
        "clientOrderId": order.client});
    if let Some(sink) = &state.push_sink {
        sink.announce(&order);
    }
    state.orders.push(order);
    if let Some(status) = state.status_after_create.take() {
        Reply::json(status, "")
    } else if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        Reply::Drop
    } else {
        success(&reply)
    }
}

fn cancel(state: &mut State, params: &[(String, String)]) -> Reply {
    let sink = state.push_sink.as_ref().map(|s| PushSink(Arc::clone(&s.0)));
    let symbol = value_of(params, "symbol").unwrap_or_default().to_owned();
    let number = value_of(params, "orderId").and_then(|n| n.parse::<i64>().ok());
    let client = value_of(params, "clientOrderId").map(str::to_owned);
    let cancelled = (!state.cancel_refused)
        .then(|| {
            state.orders.iter_mut().find(|o| {
                o.symbol == symbol
                    && o.is_open()
                    && (number == Some(o.id) || client.as_deref() == Some(o.client.as_str()))
            })
        })
        .flatten();
    match cancelled {
        Some(order) => {
            order.status = "CANCELED".to_owned();
            order.updated_ms = SystemClock.now_ms();
            let reply = success(&order_json(order));
            if let Some(sink) = &sink {
                sink.announce(order);
            }
            reply
        }
        None => refusal(100_404, "Order not exist"),
    }
}

fn history(state: &State, params: &[(String, String)]) -> Reply {
    let from: i64 = value_of(params, "startTime")
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);
    let to: i64 = value_of(params, "endTime")
        .and_then(|t| t.parse().ok())
        .unwrap_or(i64::MAX);
    let index: usize = value_of(params, "pageIndex")
        .and_then(|t| t.parse().ok())
        .unwrap_or(1)
        .max(1);
    let size: usize = value_of(params, "pageSize")
        .and_then(|t| t.parse().ok())
        .unwrap_or(100)
        .clamp(1, 100);
    let status = value_of(params, "status");
    let mut items: Vec<&FakeOrder> = state
        .orders
        .iter()
        .filter(|o| {
            value_of(params, "symbol").is_none_or(|s| s == o.symbol)
                && o.created_ms >= from
                && o.created_ms <= to
                && !o.is_open()
                && status.is_none_or(|s| s == o.status)
        })
        .collect();
    items.sort_by_key(|o| std::cmp::Reverse(o.id));
    let total = items.len();
    let page: Vec<Value> = items
        .into_iter()
        .skip((index - 1) * size)
        .take(size)
        .map(order_json)
        .collect();
    success(&json!({"orders": page, "total": total}))
}

// ---- The account stream --------------------------------------------------------------------------

/// A fake of BingX's user-data WebSocket: accepts connections with a listen key the REST fake
/// issued, answers subscriptions, sends its heartbeat, and relays whatever a test pushes. Every
/// frame is gzip-compressed binary, as BingX's are.
pub struct FakeStream {
    pub url: String,
    inner: Arc<StreamInner>,
    thread: Option<JoinHandle<()>>,
    address: String,
}

struct StreamInner {
    keys: KeyRing,
    stop: AtomicBool,
    /// Bumped to make every connection close.
    generation: AtomicU64,
    connections: AtomicU64,
    pongs: AtomicU64,
    requests: Mutex<Vec<Value>>,
    /// The listen key of each connection, in order.
    seen_keys: Mutex<Vec<String>>,
    outbox: Mutex<VecDeque<String>>,
    /// Send nothing at all (a dead feed).
    silent: AtomicBool,
    /// Treat every listen key as ended, as BingX does one that expired.
    reject_keys: AtomicBool,
    /// How often the server pings, in milliseconds.
    ping_every_ms: AtomicU64,
}

fn push_message(inner: &StreamInner, data: &Value) {
    let message = json!({"code": 0, "dataType": "spot.executionReport", "data": data,
        "success": true, "timestamp": SystemClock.now_ms()});
    inner
        .outbox
        .lock()
        .expect("outbox")
        .push_back(message.to_string());
}

/// A frame as BingX sends it: gzip-compressed, in a binary message.
fn gz_frame(text: &str) -> tungstenite::Message {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(text.as_bytes()).expect("compress");
    tungstenite::Message::Binary(encoder.finish().expect("compress").into())
}

impl FakeStream {
    pub fn start() -> Self {
        Self::start_with(KeyRing::default())
    }

    pub fn start_with(keys: KeyRing) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("address").to_string();
        let inner = Arc::new(StreamInner {
            keys,
            stop: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            pongs: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
            seen_keys: Mutex::new(Vec::new()),
            outbox: Mutex::new(VecDeque::new()),
            silent: AtomicBool::new(false),
            reject_keys: AtomicBool::new(false),
            ping_every_ms: AtomicU64::new(100),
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
            url: format!("ws://{address}/market"),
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

    /// The listen key each connection came with, in order.
    pub fn keys_seen(&self) -> Vec<String> {
        self.inner.seen_keys.lock().expect("keys").clone()
    }

    /// How many heartbeat answers clients sent.
    pub fn pongs(&self) -> u64 {
        self.inner.pongs.load(Ordering::SeqCst)
    }

    /// Queues an order report for every open connection, as the server would wrap it.
    pub fn push(&self, report: &Value) {
        push_message(&self.inner, report);
    }

    /// Where the REST fake announces its changes.
    pub fn sink(&self) -> PushSink {
        PushSink(Arc::clone(&self.inner))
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

    /// From now on, say nothing: no answer, no heartbeat.
    pub fn go_silent(&self, silent: bool) {
        self.inner.silent.store(silent, Ordering::SeqCst);
    }

    /// From now on every listen key is answered as one that has expired.
    pub fn reject_keys(&self, reject: bool) {
        self.inner.reject_keys.store(reject, Ordering::SeqCst);
    }

    /// How often the server pings.
    pub fn ping_every(&self, every: Duration) {
        self.inner.ping_every_ms.store(
            u64::try_from(every.as_millis()).unwrap_or(u64::MAX),
            Ordering::SeqCst,
        );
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

fn listen_key_of(target: &str) -> String {
    target
        .split_once('?')
        .map_or("", |(_, query)| query)
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == "listenKey")
        .map(|(_, value)| value.to_owned())
        .unwrap_or_default()
}

// The handshake callback of `tungstenite` returns a large `Err` (its own signature).
#[allow(clippy::result_large_err)]
fn serve_socket(stream: std::net::TcpStream, inner: &StreamInner) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    let mut target = String::new();
    let callback = |request: &tungstenite::handshake::server::Request,
                    response: tungstenite::handshake::server::Response| {
        request.uri().to_string().clone_into(&mut target);
        Ok(response)
    };
    let Ok(mut socket) = tungstenite::accept_hdr(stream, callback) else {
        return;
    };
    inner.connections.fetch_add(1, Ordering::SeqCst);
    let key = listen_key_of(&target);
    inner.seen_keys.lock().expect("keys").push(key.clone());
    let valid = !inner.reject_keys.load(Ordering::SeqCst)
        && inner.keys.lock().expect("keys").contains(&key);
    let generation = inner.generation.load(Ordering::SeqCst);
    let mut subscribed = false;
    let mut last_ping = Instant::now();
    let mut pings = 0_u64;
    // An unknown key is not refused at the handshake: the server says so as soon as it is open.
    if !valid
        && socket
            .send(gz_frame(
                &json!({"code": 100_401,
                    "msg": "listenKey expired, order message will not be pushed.",
                    "timestamp": SystemClock.now_ms(), "dataType": "public.listenKeyExpired"})
                .to_string(),
            ))
            .is_err()
    {
        return;
    }
    loop {
        if inner.stop.load(Ordering::SeqCst)
            || inner.generation.load(Ordering::SeqCst) != generation
        {
            let _ = socket.close(None);
            let _ = socket.flush();
            return;
        }
        let silent = inner.silent.load(Ordering::SeqCst);
        match socket.read() {
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(request) = serde_json::from_str::<Value>(text.as_str()) {
                    inner
                        .requests
                        .lock()
                        .expect("requests")
                        .push(request.clone());
                    if request.get("pong").is_some() {
                        inner.pongs.fetch_add(1, Ordering::SeqCst);
                    }
                    if silent {
                        continue;
                    }
                    if request["reqType"] == "sub" {
                        let reply = if valid && request["dataType"] == "spot.executionReport" {
                            subscribed = true;
                            json!({"code": 0, "id": request["id"], "msg": "SUCCESS",
                                "timestamp": SystemClock.now_ms()})
                        } else {
                            json!({"code": 100_401, "id": request["id"], "msg": "listenKey expired",
                                "timestamp": SystemClock.now_ms()})
                        };
                        if socket.send(gz_frame(&reply.to_string())).is_err() {
                            return;
                        }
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
        if silent {
            continue;
        }
        let every = Duration::from_millis(inner.ping_every_ms.load(Ordering::SeqCst));
        if valid && subscribed && last_ping.elapsed() >= every {
            last_ping = Instant::now();
            pings += 1;
            let ping = json!({"ping": format!("fake-ping-{pings}"),
                "time": "2026-12-22T22:25:53.437+0800"});
            if socket.send(gz_frame(&ping.to_string())).is_err() {
                return;
            }
        }
        if subscribed {
            let next = inner.outbox.lock().expect("outbox").pop_front();
            if let Some(text) = next
                && socket.send(gz_frame(&text)).is_err()
            {
                return;
            }
        }
    }
}

/// An `executionReport` in the shape of BingX's documentation, for an order in the state the
/// arguments give.
fn report(order: &FakeOrder, status: &str, filled: &str) -> Value {
    let executed: Decimal = filled.parse().unwrap_or_default();
    let price: Decimal = order.price.parse().unwrap_or_default();
    let mut data = json!({
        "e": "executionReport", "E": SystemClock.now_ms(), "s": order.symbol, "S": order.side,
        "o": order.kind, "q": order.quantity.parse::<f64>().unwrap_or_default(),
        "p": price.to_string().parse::<f64>().unwrap_or_default(),
        "x": if status == "CANCELED" { "CANCELED" } else if executed > Decimal::ZERO { "TRADE" } else { "NEW" },
        "X": status, "i": order.id, "l": 0, "z": filled.parse::<f64>().unwrap_or_default(),
        "L": 0, "n": 0, "N": "USDT", "Z": (executed * price).to_string().parse::<f64>().unwrap_or_default(),
        "Y": 0, "Q": 0, "T": SystemClock.now_ms()
    });
    // `C` is left out when the order has no client id.
    if !order.client.is_empty() {
        data["C"] = json!(order.client);
    }
    data
}

/// The fake REST API and stream together, as the conformance suite drives them.
pub struct BingxExchange {
    pub rest: FakeBingx,
    pub stream: FakeStream,
}

impl BingxExchange {
    pub fn start() -> Self {
        let keys = KeyRing::default();
        Self {
            rest: FakeBingx::start_with(Arc::clone(&keys)),
            stream: FakeStream::start_with(keys),
        }
    }

    /// From now on the REST fake announces every order it creates or cancels on the stream, as
    /// BingX does. Off by default: the conformance suite announces by hand, to test the stream's own
    /// cases.
    pub fn announce_rest_changes(&self) {
        let sink = self.stream.sink();
        self.rest.with_state(|s| s.push_sink = Some(sink));
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let (symbol, number) = super::mapping::split_id(id).expect("a compound order id");
        let number: i64 = number.parse().expect("a numeric order id");
        let order = self.rest.with_state(|s| {
            s.orders
                .iter()
                .find(|o| o.id == number && o.symbol == symbol)
                .cloned()
        });
        let order = order.expect("a known order");
        self.stream
            .push(&report(&order, bingx_status(status, filled), filled));
    }
}

impl crate::testing::conformance::Exchange for BingxExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Bingx
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(UID)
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
        self.rest.with_state(|s| {
            s.orders
                .iter()
                .map(|o| super::mapping::compound_id(&o.symbol, &o.id.to_string()))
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
        // The order is already filled in the fake, so BingX's "order not exist" is what it says.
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
