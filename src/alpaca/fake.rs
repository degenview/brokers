//! A stateful stand-in for Alpaca's Trading API (REST), its market-data snapshot and its
//! `trade_updates` stream, for tests. It keeps orders and fills, checks the two key headers of
//! every request the way Alpaca does, honours the requests this crate makes and replies in the
//! shapes of the published OpenAPI specification. Behaviour switches let a test model the
//! failures that matter: an order accepted whose reply is lost, a refusal, a rate limit, a
//! revoked key, a stop of the stream.
//!
//! The shapes are **constructed from the specification, not captured from the live service.**
//!
//! One server answers the trading paths and the data path (`/v2/stocks/{symbol}/snapshot`), so a
//! test points both of the connection's hosts at it.

use std::collections::{HashMap, VecDeque};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::wire::format_time_ms;
use super::{FIELD_KEY_ID, FIELD_SECRET_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const KEY_ID: &str = "PKFAKEALPACAKEYID0123";
pub const SECRET_KEY: &str = "fake-alpaca-secret-key-0123456789ABCDEFGHIJKLMNOPQRSTUV";
/// The account every fake belongs to.
pub const ACCOUNT_ID: &str = "7f2b8d1e-3c4a-4e5b-9a6c-1d2e3f4a5b6c";
/// A stock that splits into parts of a share, priced at [`PRICE`].
pub const MARKET: &str = "FAKE";
/// A stock that trades in whole shares only.
pub const WHOLE_MARKET: &str = "WHOLE";
pub const PRICE: &str = "1000.00";

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_KEY_ID, KEY_ID)
        .with(FIELD_SECRET_KEY, SECRET_KEY)
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: String,
    pub client_id: String,
    pub symbol: String,
    pub side: String,
    pub kind: String,
    pub tif: String,
    pub qty: Option<String>,
    pub notional: Option<String>,
    pub limit: Option<String>,
    pub stop: Option<String>,
    pub status: String,
    pub filled: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// The order that replaced this one.
    pub replaced_by: Option<String>,
    /// What Alpaca says the order does to a position: the body's `position_intent`, else the
    /// intent it infers (a purchase opens, a sale closes).
    pub position_intent: Option<String>,
}

#[derive(Clone, Debug)]
pub struct FakeFill {
    pub id: String,
    pub order_id: String,
    pub symbol: String,
    pub side: String,
    pub qty: String,
    pub price: String,
    pub time_ms: i64,
}

pub struct State {
    pub orders: Vec<FakeOrder>,
    pub fills: Vec<FakeFill>,
    next_id: u64,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the funds would be.
    pub refuse_create: bool,
    /// Answer the next N requests with 429.
    pub rate_limit_next: usize,
    /// Answer every request 401, as a revoked key would.
    pub revoked: bool,
    /// Create the next order, then answer it with this HTTP status instead of success.
    pub status_after_create: Option<u16>,
    /// Answer the next order write with this status, doing nothing.
    pub status_for_next_write: Option<u16>,
    /// The account's own `status`.
    pub account_status: String,
    pub trading_blocked: bool,
    pub buying_power: String,
    /// Whether the market is open (`/v2/clock`).
    pub market_open: bool,
    /// Refuse the consolidated feed, as an account without the paid plan is.
    pub reject_other_feeds: bool,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
    /// Every `POST /v2/orders` body.
    pub order_bodies: Vec<Value>,
    /// Every `PATCH` body.
    pub patch_bodies: Vec<Value>,
    /// Replace the order, then answer the change with this HTTP status: the answer is lost, the
    /// change is not.
    pub status_after_replace: Option<u16>,
    /// The order made by a replace fills at once, so no list of open orders ever shows it.
    pub fill_replacement: bool,
    /// Orders (by id) that are sent in a form the adapter cannot read, as an odd row would be.
    pub unreadable: Vec<String>,
    /// Fills (by id) that are sent in a form the adapter cannot read.
    pub unreadable_fills: Vec<String>,
    /// Answer 500 to the lookup of what replaced an order, for as long as the nth read (counting
    /// from 1) of a replaced order has not been made. The runtime reads such an order and then
    /// asks what replaced it, and a read is tried three times: so reads come in fours, the first
    /// answered and the next three (the lookup and its two repeats) refused.
    pub fail_replaced_lookups_through: Option<u32>,
    /// How many times an order that has been replaced was read.
    pub replaced_reads: u32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            orders: Vec::new(),
            fills: Vec::new(),
            next_id: 0,
            drop_reply_after_create: false,
            refuse_create: false,
            rate_limit_next: 0,
            revoked: false,
            status_after_create: None,
            status_for_next_write: None,
            account_status: "ACTIVE".to_owned(),
            trading_blocked: false,
            buying_power: "40000.00".to_owned(),
            market_open: true,
            reject_other_feeds: true,
            requests_seen: Vec::new(),
            order_bodies: Vec::new(),
            patch_bodies: Vec::new(),
            status_after_replace: None,
            fill_replacement: false,
            unreadable: Vec::new(),
            unreadable_fills: Vec::new(),
            fail_replaced_lookups_through: None,
            replaced_reads: 0,
        }
    }
}

pub struct FakeAlpaca {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn is_open(status: &str) -> bool {
    matches!(
        status,
        "new"
            | "partially_filled"
            | "accepted"
            | "pending_new"
            | "pending_cancel"
            | "pending_replace"
    )
}

/// An order as listed: unreadable when the test says so (a number where Alpaca sends a string).
fn listed(state: &State, order: &FakeOrder) -> Value {
    let mut value = order_json(order);
    if state.unreadable.contains(&order.id) {
        value["filled_qty"] = json!(7);
    }
    value
}

fn order_json(order: &FakeOrder) -> Value {
    let filled: Decimal = order.filled.parse().unwrap_or_default();
    json!({
        "id": order.id, "client_order_id": order.client_id,
        "created_at": format_time_ms(order.created_ms),
        "updated_at": format_time_ms(order.updated_ms),
        "submitted_at": format_time_ms(order.created_ms),
        "filled_at": null, "expired_at": null, "canceled_at": null, "failed_at": null,
        "replaced_at": null, "replaced_by": order.replaced_by, "replaces": null,
        "asset_id": "904837e3-3b76-47ec-b432-046db621571b",
        "symbol": order.symbol, "asset_class": "us_equity",
        "notional": order.notional, "qty": order.qty, "filled_qty": order.filled,
        "filled_avg_price": if filled > Decimal::ZERO { json!(PRICE) } else { Value::Null },
        "order_class": "", "position_intent": order.position_intent, "order_type": order.kind, "type": order.kind, "side": order.side,
        "time_in_force": order.tif, "limit_price": order.limit, "stop_price": order.stop,
        "status": order.status, "extended_hours": false, "legs": null,
        "trail_percent": null, "trail_price": null, "hwm": null
    })
}

fn fill_json(fill: &FakeFill, order: Option<&FakeOrder>) -> Value {
    let total: Decimal = order
        .and_then(|o| o.qty.as_ref())
        .and_then(|q| q.parse().ok())
        .unwrap_or_default();
    let done: Decimal = order
        .map(|o| o.filled.parse().unwrap_or_default())
        .unwrap_or_default();
    json!({
        "activity_type": "FILL", "id": fill.id, "cum_qty": done.to_string(),
        "leaves_qty": (total - done).max(Decimal::ZERO).to_string(),
        "price": fill.price, "qty": fill.qty, "side": fill.side, "symbol": fill.symbol,
        "transaction_time": format_time_ms(fill.time_ms), "order_id": fill.order_id,
        "type": if total > done { "partial_fill" } else { "fill" },
        "order_status": order.map_or("filled", |o| o.status.as_str())
    })
}

/// What a conformance scenario calls a status, in Alpaca's words.
fn alpaca_status(status: &str, filled: &str) -> &'static str {
    match status {
        "FILLED" => "filled",
        "CANCELLED" | "CANCELED" => "canceled",
        _ if filled.parse::<Decimal>().unwrap_or_default() > Decimal::ZERO => "partially_filled",
        _ => "new",
    }
}

fn refusal(status: u16, code: i64, message: &str) -> Reply {
    Reply::json(
        status,
        json!({"code": code, "message": message}).to_string(),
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
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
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

impl FakeAlpaca {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            state
                .requests_seen
                .push(format!("{} {}", request.method, request.path()));
            if state.revoked
                || request.header("apca-api-key-id") != Some(KEY_ID)
                || request.header("apca-api-secret-key") != Some(SECRET_KEY)
            {
                return refusal(401, 40_110_000, "request is not authorized");
            }
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                return refusal(429, 42_910_000, "rate limit exceeded")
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
    /// stream. Adds a fill when the filled amount grows.
    pub fn set_order(&self, id: &str, status: &str, filled: &str) {
        self.with_state(|state| {
            let index = state
                .orders
                .iter()
                .position(|o| o.id == id)
                .expect("a known order");
            let before: Decimal = state.orders[index].filled.parse().unwrap_or_default();
            let after: Decimal = filled.parse().unwrap_or_default();
            let now = SystemClock.now_ms();
            state.orders[index].status = alpaca_status(status, filled).to_owned();
            state.orders[index].filled = filled.to_owned();
            state.orders[index].updated_ms = now;
            if after > before {
                let n = u64::try_from(state.fills.len()).unwrap_or(0) + 1;
                let order = &state.orders[index];
                let fill = FakeFill {
                    id: format!(
                        "{}::{}",
                        format_time_ms(now).replace(['-', ':', '.', 'T', 'Z'], ""),
                        uuid(n)
                    ),
                    order_id: order.id.clone(),
                    symbol: order.symbol.clone(),
                    side: order.side.clone(),
                    qty: (after - before).to_string(),
                    price: PRICE.to_owned(),
                    time_ms: now + i64::try_from(n).unwrap_or(0),
                };
                state.fills.push(fill);
            }
        });
    }

    pub fn posts_to_create(&self) -> usize {
        self.with_state(|s| {
            s.requests_seen
                .iter()
                .filter(|r| r.as_str() == "POST /v2/orders")
                .count()
        })
    }
}

fn asset_json(symbol: &str, fractionable: bool) -> Value {
    json!({
        "id": "904837e3-3b76-47ec-b432-046db621571b", "class": "us_equity", "exchange": "NASDAQ",
        "symbol": symbol, "name": format!("{symbol} Corporation"), "status": "active",
        "tradable": true, "marginable": true, "shortable": true, "easy_to_borrow": true,
        "fractionable": fractionable, "attributes": []
    })
}

fn next_order(state: &mut State) -> u64 {
    state.next_id += 1;
    state.next_id
}

fn route(state: &mut State, request: &RecordedRequest) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    let query = params(request);
    match (method, path) {
        ("GET", "/v2/account") => Reply::json(
            200,
            json!({
                "id": ACCOUNT_ID, "account_number": "PA0000000000", "status": state.account_status,
                "currency": "USD", "cash": "10000.00", "portfolio_value": "10500.00",
                "buying_power": state.buying_power, "pattern_day_trader": false,
                "trading_blocked": state.trading_blocked, "transfers_blocked": false,
                "account_blocked": false, "trade_suspended_by_user": false,
                "shorting_enabled": false, "multiplier": "2", "equity": "10500.00"
            })
            .to_string(),
        ),
        ("GET", "/v2/positions") => Reply::json(
            200,
            json!([{
                "asset_id": "904837e3-3b76-47ec-b432-046db621571b", "symbol": MARKET,
                "exchange": "NASDAQ", "asset_class": "us_equity", "qty": "5",
                "qty_available": "3", "side": "long", "avg_entry_price": "900.00",
                "market_value": "5000.00"
            }])
            .to_string(),
        ),
        ("GET", "/v2/clock") => Reply::json(
            200,
            json!({"timestamp": "2022-02-02T10:00:00-05:00", "is_open": state.market_open,
                "next_open": "2022-02-03T09:30:00-05:00", "next_close": "2022-02-02T16:00:00-05:00"})
            .to_string(),
        ),
        ("GET", "/v2/assets") => Reply::json(
            200,
            json!([asset_json(MARKET, true), asset_json(WHOLE_MARKET, false),
                {"class": "crypto", "symbol": "BTC/USD", "status": "active", "tradable": true}])
            .to_string(),
        ),
        ("GET", asset) if asset.starts_with("/v2/assets/") => {
            match &asset["/v2/assets/".len()..] {
                MARKET => Reply::json(200, asset_json(MARKET, true).to_string()),
                WHOLE_MARKET => Reply::json(200, asset_json(WHOLE_MARKET, false).to_string()),
                _ => refusal(404, 40_410_000, "asset not found"),
            }
        }
        ("GET", snapshot) if snapshot.starts_with("/v2/stocks/") && snapshot.ends_with("/snapshot") => {
            if state.reject_other_feeds && query.get("feed").map(String::as_str) != Some("iex") {
                return refusal(403, 40_310_000, "subscription does not permit querying recent SIP data");
            }
            let symbol = &snapshot["/v2/stocks/".len()..snapshot.len() - "/snapshot".len()];
            if symbol != MARKET && symbol != WHOLE_MARKET {
                return refusal(404, 40_410_000, "asset not found");
            }
            let stamp = format_time_ms(SystemClock.now_ms());
            Reply::json(
                200,
                json!({"latestTrade": {"t": stamp, "x": "V", "p": 1000.0, "s": 10},
                    "latestQuote": {"t": stamp, "ax": "V", "ap": 1000.5, "as": 1, "bx": "V",
                        "bp": 999.5, "bs": 1}})
                .to_string(),
            )
        }
        ("POST" | "PATCH" | "DELETE", "/v2/orders") | ("PATCH" | "DELETE", _)
            if state.status_for_next_write.is_some() && path.starts_with("/v2/orders") =>
        {
            let status = state.status_for_next_write.take().unwrap_or(500);
            refusal(status, 50_010_000, "internal server error")
        }
        ("POST", "/v2/orders") => create(state, request),
        ("GET", "/v2/orders") => list_orders(state, &query),
        ("GET", "/v2/orders:by_client_order_id") => {
            let wanted = query.get("client_order_id").cloned().unwrap_or_default();
            match state.orders.iter().find(|o| o.client_id == wanted) {
                Some(order) => Reply::json(200, listed(state, order).to_string()),
                None => refusal(404, 40_410_000, "order not found"),
            }
        }
        (_, order) if order.starts_with("/v2/orders/") => {
            single_order(state, method, &order["/v2/orders/".len()..], request)
        }
        ("GET", "/v2/account/activities/FILL") => list_fills(state, &query),
        _ => Reply::json(404, "404 page not found"),
    }
}

fn create(state: &mut State, request: &RecordedRequest) -> Reply {
    let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
        return refusal(400, 40_010_000, "request body format is invalid");
    };
    state.order_bodies.push(body.clone());
    if state.refuse_create {
        state.refuse_create = false;
        return refusal(403, 40_310_000, "insufficient buying power");
    }
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::to_owned);
    let client_id = text("client_order_id").unwrap_or_default();
    if state.orders.iter().any(|o| o.client_id == client_id) {
        return refusal(422, 40_010_001, "client_order_id must be unique");
    }
    let symbol = text("symbol").unwrap_or_default();
    if symbol != MARKET && symbol != WHOLE_MARKET {
        return refusal(404, 40_410_000, &format!("asset \"{symbol}\" not found"));
    }
    let Some(qty) = text("qty").or_else(|| text("notional")) else {
        return refusal(422, 42_210_000, "qty or notional is required");
    };
    let _ = qty;
    let n = next_order(state);
    let now = SystemClock.now_ms();
    let order = FakeOrder {
        id: uuid(n),
        client_id,
        symbol,
        side: text("side").unwrap_or_default(),
        kind: text("type").unwrap_or_default(),
        tif: text("time_in_force").unwrap_or_default(),
        qty: text("qty"),
        notional: text("notional"),
        limit: text("limit_price"),
        stop: text("stop_price"),
        status: "accepted".to_owned(),
        filled: "0".to_owned(),
        created_ms: now,
        updated_ms: now,
        replaced_by: None,
        position_intent: Some(text("position_intent").unwrap_or_else(|| {
            if text("side").as_deref() == Some("sell") {
                "sell_to_close".to_owned()
            } else {
                "buy_to_open".to_owned()
            }
        })),
    };
    // `accepted` is how a new order is first reported; the venue makes it `new` a moment later.
    let mut shown = order.clone();
    shown.status = "accepted".to_owned();
    let reply = order_json(&shown);
    let mut stored = order;
    stored.status = "new".to_owned();
    state.orders.push(stored);
    if let Some(status) = state.status_after_create.take() {
        refusal(status, 50_010_000, "internal server error")
    } else if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        Reply::Drop
    } else {
        Reply::json(200, reply.to_string())
    }
}

fn single_order(state: &mut State, method: &str, id: &str, request: &RecordedRequest) -> Reply {
    let Some(index) = state.orders.iter().position(|o| o.id == id) else {
        return refusal(404, 40_410_000, "order not found");
    };
    match method {
        "GET" => {
            if state.orders[index].status == "replaced" {
                state.replaced_reads += 1;
                if !(state.replaced_reads - 1).is_multiple_of(4)
                    && state
                        .fail_replaced_lookups_through
                        .is_some_and(|last| state.replaced_reads <= last)
                {
                    return refusal(500, 50_010_000, "internal server error");
                }
            }
            Reply::json(200, order_json(&state.orders[index]).to_string())
        }
        "DELETE" => {
            if !matches!(
                state.orders[index].status.as_str(),
                "new" | "partially_filled" | "accepted"
            ) {
                return refusal(422, 42_210_000, "order is not cancelable");
            }
            state.orders[index].status = "pending_cancel".to_owned();
            Reply::json(204, "")
        }
        "PATCH" => {
            let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
                return refusal(400, 40_010_000, "request body format is invalid");
            };
            state.patch_bodies.push(body.clone());
            if !matches!(
                state.orders[index].status.as_str(),
                "new" | "partially_filled"
            ) {
                return refusal(422, 42_210_000, "order is not replaceable");
            }
            let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::to_owned);
            let n = next_order(state);
            let now = SystemClock.now_ms();
            let old = state.orders[index].clone();
            let new = FakeOrder {
                id: uuid(n),
                client_id: format!("{}-r{n}", old.client_id),
                qty: text("qty").or(old.qty.clone()),
                limit: text("limit_price").or(old.limit.clone()),
                stop: text("stop_price").or(old.stop.clone()),
                status: "new".to_owned(),
                filled: "0".to_owned(),
                created_ms: now,
                updated_ms: now,
                replaced_by: None,
                ..old
            };
            state.orders[index].status = "replaced".to_owned();
            state.orders[index].replaced_by = Some(new.id.clone());
            let mut new = new;
            if state.fill_replacement {
                new.status = "filled".to_owned();
                new.filled = new.qty.clone().unwrap_or_default();
            }
            let reply = order_json(&new);
            state.orders.push(new);
            if let Some(status) = state.status_after_replace.take() {
                return refusal(status, 50_010_000, "internal server error");
            }
            Reply::json(200, reply.to_string())
        }
        _ => Reply::json(404, "404 page not found"),
    }
}

fn list_orders(state: &State, query: &HashMap<String, String>) -> Reply {
    let status = query.get("status").map_or("open", String::as_str);
    let limit: usize = query
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(50);
    let symbols: Vec<&str> = query
        .get("symbols")
        .map(|s| s.split(',').collect())
        .unwrap_or_default();
    let mut rows: Vec<&FakeOrder> = state
        .orders
        .iter()
        .filter(|o| match status {
            "open" => is_open(&o.status),
            "closed" => !is_open(&o.status),
            _ => true,
        })
        .filter(|o| symbols.is_empty() || symbols.contains(&o.symbol.as_str()))
        .collect();
    // Newest first.
    rows.sort_by(|a, b| b.id.cmp(&a.id));
    if let Some(before) = query.get("before_order_id") {
        rows.retain(|o| o.id.as_str() < before.as_str());
    }
    let page: Vec<Value> = rows
        .into_iter()
        .take(limit)
        .map(|order| listed(state, order))
        .collect();
    Reply::json(200, Value::Array(page).to_string())
}

fn list_fills(state: &State, query: &HashMap<String, String>) -> Reply {
    let size: usize = query
        .get("page_size")
        .and_then(|l| l.parse().ok())
        .unwrap_or(100);
    let order = query.get("order_id");
    let mut rows: Vec<&FakeFill> = state
        .fills
        .iter()
        .filter(|f| order.is_none_or(|o| o == &f.order_id))
        .collect();
    rows.sort_by_key(|f| std::cmp::Reverse(f.time_ms));
    if let Some(token) = query.get("page_token")
        && let Some(at) = rows.iter().position(|f| &f.id == token)
    {
        rows.drain(..=at);
    }
    let page: Vec<Value> = rows
        .into_iter()
        .take(size)
        .map(|f| {
            let mut row = fill_json(f, state.orders.iter().find(|o| o.id == f.order_id));
            if state.unreadable_fills.contains(&f.id) {
                row["qty"] = json!(7);
            }
            row
        })
        .collect();
    Reply::json(200, Value::Array(page).to_string())
}

// ---- The account stream --------------------------------------------------------------------------

/// A fake of Alpaca's trading WebSocket: accepts connections, checks the `auth` message's key and
/// secret, answers the `listen` request, then relays whatever a test pushes. As the real server
/// does, it sends its frames as binary.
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
            url: format!("ws://{address}/stream"),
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

    /// Queues a `trade_updates` message for every open connection.
    pub fn push(&self, event: &str, order: &Value) {
        let message = json!({"stream": "trade_updates",
            "data": {"event": event, "timestamp": "2022-02-02T18:55:09.981Z", "order": order}});
        self.push_raw(&message.to_string());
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
            .send(tungstenite::Message::Binary(
                value.to_string().into_bytes().into(),
            ))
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
                        Some("auth") => {
                            authorized =
                                request["key"] == KEY_ID && request["secret"] == SECRET_KEY;
                            let status = if authorized {
                                "authorized"
                            } else {
                                "unauthorized"
                            };
                            let reply = json!({"stream": "authorization",
                                "data": {"action": if authorized { "authenticate" } else { "auth" },
                                    "message": if authorized { "" } else { "code=401, message=Unauthorized" },
                                    "status": status}});
                            if !send(&mut socket, &reply) || !authorized {
                                let _ = socket.close(None);
                                let _ = socket.flush();
                                return;
                            }
                        }
                        Some("listen") if authorized => {
                            listening = true;
                            let reply = json!({"stream": "listening",
                                "data": {"streams": ["trade_updates"]}});
                            if !send(&mut socket, &reply) {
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
                && socket
                    .send(tungstenite::Message::Binary(text.into_bytes().into()))
                    .is_err()
            {
                return;
            }
        }
    }
}

/// The fake REST API and stream together, as the conformance suite drives them.
pub struct AlpacaExchange {
    pub rest: FakeAlpaca,
    pub stream: FakeStream,
    paper: bool,
}

impl AlpacaExchange {
    pub fn start(paper: bool) -> Self {
        Self {
            rest: FakeAlpaca::start(),
            stream: FakeStream::start(),
            paper,
        }
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let order = self.rest.with_state(|s| {
            s.orders
                .iter()
                .find(|o| o.id == id)
                .map(order_json)
                .expect("a known order")
        });
        let alpaca = alpaca_status(status, filled);
        let mut order = order;
        order["status"] = json!(alpaca);
        order["filled_qty"] = json!(filled);
        let event = match alpaca {
            "filled" => "fill",
            "partially_filled" => "partial_fill",
            "canceled" => "canceled",
            _ => "new",
        };
        self.stream.push(event, &order);
    }
}

impl crate::testing::conformance::Exchange for AlpacaExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        if self.paper {
            &super::AlpacaPaper
        } else {
            &super::Alpaca
        }
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(ACCOUNT_ID)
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
        // A part of a share lasts the day: the one time in force Alpaca allows for it. At 1000.00
        // a share, 0.001 of one is the dollar Alpaca's minimum order is worth.
        OrderDraft {
            product: ProductId::new(MARKET),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: "0.001".parse().expect("decimal"),
                price: PRICE.parse().expect("decimal"),
                tif: TimeInForce::Day,
                post_only: false,
            },
        }
    }

    fn off_increment_draft(&self) -> crate::model::types::OrderDraft {
        use crate::model::types::OrderKind;
        let mut draft = self.draft();
        if let OrderKind::Limit { price, .. } = &mut draft.kind {
            *price = "1000.005".parse().expect("decimal");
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
            .with_state(|s| s.orders.iter().map(|o| o.id.clone()).collect())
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
        // The order is already filled in the fake, so Alpaca's "not cancelable" is what it says.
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
