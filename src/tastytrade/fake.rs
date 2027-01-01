//! A stateful stand-in for tastytrade's REST API and account streamer, for tests. It issues access
//! tokens for the two secrets, checks them (and the `User-Agent`) on every request, keeps orders
//! and fills, and replies in the shapes of the developer documentation. Behaviour switches let a
//! test model the failures that matter: an order accepted whose reply is lost, a refusal, a rate
//! limit, a removed grant, a stop of the stream.
//!
//! The shapes are **constructed from the documentation, not captured from the live service.**

use std::collections::{HashMap, VecDeque};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine;
use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::{FIELD_CLIENT_SECRET, FIELD_REFRESH_TOKEN};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const CLIENT_SECRET: &str = "fake-client-secret-0123456789abcdef";
pub const REFRESH_TOKEN: &str = "fake-refresh-token-0123456789abcdef";
/// The account every fake belongs to.
pub const ACCOUNT: &str = "5WT00001";
/// A stock priced at [`PRICE`], of which the account holds five shares.
pub const MARKET: &str = "FAKE";
/// A share class, spelt with a slash.
pub const CLASS_MARKET: &str = "FAKE/B";
/// The sandbox's tickers with scripted outcomes, once listed: rests, fills at once, is rejected.
pub const RESTING_MARKET: &str = "TK";
pub const FILLED_MARKET: &str = "SWBI";
pub const REJECTED_MARKET: &str = "NAT";
pub const PRICE: &str = "1000.00";

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_CLIENT_SECRET, CLIENT_SECRET)
        .with(FIELD_REFRESH_TOKEN, REFRESH_TOKEN)
}

#[derive(Clone, Debug)]
pub struct FakeFill {
    pub id: String,
    pub quantity: String,
    pub time_ms: i64,
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: String,
    pub client_id: String,
    /// The body it was made from, or changed to.
    pub body: Value,
    pub status: String,
    pub filled: String,
    pub fills: Vec<FakeFill>,
    pub replacing: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

pub struct State {
    pub orders: Vec<FakeOrder>,
    next_id: u64,
    next_token: u64,
    tokens: Vec<String>,
    /// The scopes a token claims.
    pub scope: String,
    /// The accounts the sign-in lists.
    pub accounts: Vec<String>,
    /// The stocks that exist, besides the index.
    pub listed: Vec<String>,
    pub frozen: bool,
    pub authority: String,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the funds would be.
    pub refuse_create: bool,
    /// Refuse every dry run.
    pub refuse_dry_run: bool,
    /// Answer the next N requests with 429.
    pub rate_limit_next: usize,
    /// The grant was removed: no token is issued and none is accepted.
    pub revoked: bool,
    /// Create the next order, then answer it with this HTTP status instead of success.
    pub status_after_create: Option<u16>,
    /// Answer the next order write with this status, doing nothing.
    pub status_for_next_write: Option<u16>,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
    /// Every body sent to create an order.
    pub order_bodies: Vec<Value>,
    /// The `Accept-Version` of every order request.
    pub versions: Vec<Option<String>>,
    /// Every `PATCH` body.
    pub patch_bodies: Vec<Value>,
    /// The most orders one page of `orders/live` lists.
    pub live_page: usize,
    /// Where an order's changes are announced, once a test asks for it.
    push: Option<Arc<StreamInner>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            orders: Vec::new(),
            next_id: 1_000,
            next_token: 0,
            tokens: Vec::new(),
            scope: "read trade openid".to_owned(),
            accounts: vec![ACCOUNT.to_owned()],
            listed: vec![MARKET.to_owned(), CLASS_MARKET.to_owned()],
            frozen: false,
            authority: "owner".to_owned(),
            drop_reply_after_create: false,
            refuse_create: false,
            refuse_dry_run: false,
            rate_limit_next: 0,
            revoked: false,
            status_after_create: None,
            status_for_next_write: None,
            requests_seen: Vec::new(),
            order_bodies: Vec::new(),
            versions: Vec::new(),
            patch_bodies: Vec::new(),
            live_page: 200,
            push: None,
        }
    }
}

pub struct FakeTastytrade {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn rfc3339(ms: i64) -> Value {
    json!(crate::time::format_rfc3339_ms(ms))
}

fn is_working(status: &str) -> bool {
    matches!(
        status,
        "Received" | "Routed" | "Live" | "Cancel Requested" | "Replace Requested"
    )
}

fn remaining(order: &FakeOrder) -> Decimal {
    let quantity: Decimal = order.body["legs"][0]["quantity"]
        .to_string()
        .trim_matches('"')
        .parse()
        .unwrap_or_default();
    (quantity - order.filled.parse::<Decimal>().unwrap_or_default()).max(Decimal::ZERO)
}

fn order_json(order: &FakeOrder) -> Value {
    let body = &order.body;
    let leg = &body["legs"][0];
    let price = body.get("price").cloned().unwrap_or(Value::Null);
    let fills: Vec<Value> = order
        .fills
        .iter()
        .map(|fill| {
            json!({"fill-id": fill.id, "quantity": fill.quantity, "fill-price": PRICE,
                "filled-at": rfc3339(fill.time_ms), "destination-venue": "FAKE"})
        })
        .collect();
    json!({
        "id": order.id.parse::<u64>().unwrap_or_default(),
        "account-number": ACCOUNT,
        "status": order.status,
        "order-type": body["order-type"], "time-in-force": body["time-in-force"],
        "price": price, "price-effect": body.get("price-effect"),
        "stop-trigger": body.get("stop-trigger"),
        "external-identifier": order.client_id,
        "replacing-order-id": order.replacing,
        "received-at": rfc3339(order.created_ms), "updated-at": order.updated_ms,
        "underlying-symbol": leg["symbol"], "underlying-instrument-type": "Equity",
        "legs": [{"instrument-type": "Equity", "symbol": leg["symbol"], "action": leg["action"],
            "quantity": leg["quantity"].to_string().trim_matches('"'),
            "remaining-quantity": remaining(order).to_string(), "fills": fills}],
    })
}

/// What a conformance scenario calls a status, in tastytrade's words.
fn tastytrade_status(status: &str) -> &'static str {
    match status {
        "FILLED" => "Filled",
        "CANCELLED" | "CANCELED" => "Cancelled",
        _ => "Live",
    }
}

fn refusal(status: u16, code: &str, message: &str) -> Reply {
    Reply::json(
        status,
        json!({"error": {"code": code, "message": message}}).to_string(),
    )
}

fn data(value: Value) -> Reply {
    Reply::json(200, json!({"data": value, "context": "/fake"}).to_string())
}

fn page(items: Vec<Value>, offset: usize, per_page: usize) -> Reply {
    let total = items.len().div_ceil(per_page.max(1));
    let items: Vec<Value> = items
        .into_iter()
        .skip(offset * per_page)
        .take(per_page)
        .collect();
    Reply::json(
        200,
        json!({"data": {"items": items}, "context": "/fake",
            "pagination": {"per-page": per_page, "page-offset": offset, "total-pages": total}})
        .to_string(),
    )
}

fn decode(text: &str) -> String {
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
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

impl FakeTastytrade {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            state
                .requests_seen
                .push(format!("{} {}", request.method, request.path()));
            if request.path().contains("/orders") {
                state
                    .versions
                    .push(request.header("accept-version").map(str::to_owned));
            }
            if request.header("user-agent").is_none() {
                return Reply::json(401, "<html>unauthorized</html>");
            }
            if request.path() == "/oauth/token" {
                return token(&mut state, request);
            }
            let bearer = request
                .header("authorization")
                .and_then(|value| value.strip_prefix("Bearer "));
            if state.revoked || !bearer.is_some_and(|t| state.tokens.iter().any(|k| k == t)) {
                return refusal(401, "unauthorized", "No valid access token was provided.");
            }
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                return refusal(429, "too_many_requests", "rate limit exceeded")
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

    /// Changes an order (as if it traded or was cancelled) without telling any stream. Adds a
    /// fill when the filled amount grows.
    pub fn set_order(&self, id: &str, status: &str, filled: &str) {
        self.with_state(|state| {
            let order = state
                .orders
                .iter_mut()
                .find(|o| o.id == id)
                .expect("a known order");
            let before: Decimal = order.filled.parse().unwrap_or_default();
            let after: Decimal = filled.parse().unwrap_or_default();
            let now = SystemClock.now_ms();
            order.status = tastytrade_status(status).to_owned();
            order.filled = filled.to_owned();
            order.updated_ms = now;
            if after > before {
                let n = order.fills.len() + 1;
                order.fills.push(FakeFill {
                    id: n.to_string(),
                    quantity: (after - before).to_string(),
                    time_ms: now + i64::try_from(n).unwrap_or(0),
                });
            }
        });
    }

    pub fn posts_to_create(&self) -> usize {
        let path = format!("POST /accounts/{ACCOUNT}/orders");
        self.with_state(|s| s.requests_seen.iter().filter(|r| **r == path).count())
    }
}

fn token(state: &mut State, request: &RecordedRequest) -> Reply {
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    if state.revoked
        || body["grant_type"] != "refresh_token"
        || body["client_secret"] != CLIENT_SECRET
        || body["refresh_token"] != REFRESH_TOKEN
    {
        return refusal(400, "invalid_grant", "Grant revoked");
    }
    state.next_token += 1;
    let claims = json!({"scope": state.scope, "n": state.next_token}).to_string();
    let token = format!(
        "eyJhbGciOiJFUzI1NiJ9.{}.fakesignature",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims)
    );
    state.tokens.push(token.clone());
    Reply::json(
        200,
        json!({"access_token": token, "token_type": "Bearer", "expires_in": 900}).to_string(),
    )
}

fn equity(symbol: &str) -> Value {
    json!({"symbol": symbol, "description": format!("{symbol} Corporation"), "active": true,
        "is-index": false, "streamer-symbol": symbol,
        "tick-sizes": [{"value": "0.0001", "threshold": "1.0"}, {"value": "0.01"}]})
}

fn route(state: &mut State, request: &RecordedRequest) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    let query = params(request);
    let number = |key: &str, default: usize| {
        query
            .get(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let account = format!("/accounts/{ACCOUNT}/");
    if path.contains("/orders")
        && request
            .header("accept-version")
            .is_some_and(|version| version != "20261012")
    {
        return refusal(406, "406", "The requested version is not supported.");
    }
    if method == "GET" && path == "/customers/me/accounts" {
        let items: Vec<Value> = state
            .accounts
            .iter()
            .map(|n| {
                json!({"account": {"account-number": n, "account-type-name": "Individual",
                    "nickname": "Individual", "is-closed": false},
                    "authority-level": state.authority})
            })
            .collect();
        return data(json!({ "items": items }));
    }
    if method == "GET" && path == "/instruments/equities/active" {
        let mut items: Vec<Value> = state.listed.iter().map(|s| equity(s)).collect();
        items.push(json!({"symbol": "FIDX", "is-index": true}));
        return page(items, number("page-offset", 0), number("per-page", 1000));
    }
    if method == "GET"
        && let Some(symbol) = path.strip_prefix("/instruments/equities/")
    {
        let symbol = decode(symbol);
        return if state.listed.contains(&symbol) {
            data(equity(&symbol))
        } else {
            refusal(404, "not_found", "Instrument not found")
        };
    }
    if method == "GET" && path == "/market-data/by-type" {
        let now = SystemClock.now_ms();
        let items: Vec<Value> = query
            .get("equity")
            .map(|list| {
                list.split(',')
                    .filter(|s| state.listed.iter().any(|l| l == s))
                    .map(|s| {
                        json!({"symbol": s, "bid": "999.50", "ask": "1000.50",
                            "last": "1000.00", "updated-at": rfc3339(now)})
                    })
                    .collect()
            })
            .unwrap_or_default();
        return data(json!({ "items": items }));
    }
    let Some(rest) = path.strip_prefix(&account) else {
        return refusal(404, "not_found", "No such route");
    };
    if method != "GET"
        && !rest.ends_with("dry-run")
        && let Some(status) = state.status_for_next_write.take()
    {
        return refusal(status, "server_error", "internal server error");
    }
    match (method, rest) {
        ("GET", "trading-status") => {
            data(json!({"is-closed": false, "is-frozen": state.frozen, "is-closing-only": false}))
        }
        ("GET", "balances") => data(
            json!({"account-number": ACCOUNT, "cash-balance": "10000.00",
            "equity-buying-power": "20000.00"}),
        ),
        ("GET", "positions") => data(json!({"items": [
            {"symbol": MARKET, "instrument-type": "Equity", "quantity": "5",
                "quantity-direction": "Long", "restricted-quantity": "0"},
            {"symbol": "OPT", "instrument-type": "Equity Option", "quantity": "1",
                "quantity-direction": "Long"}
        ]})),
        ("POST", "orders/dry-run") => dry_run(state),
        ("POST", "orders") => create(state, request),
        ("GET", "orders/live") => {
            let items: Vec<Value> = state.orders.iter().rev().map(order_json).collect();
            let per_page = number("per-page", 100).min(state.live_page);
            page(items, number("page-offset", 0), per_page)
        }
        ("GET", "orders") if !query.contains_key("start-date") => refusal(
            400,
            "validation_error",
            "start-date or start-at is required",
        ),
        ("GET", "orders") => {
            let symbol = query.get("underlying-symbol");
            let items: Vec<Value> = state
                .orders
                .iter()
                .rev()
                .filter(|o| symbol.is_none_or(|s| o.body["legs"][0]["symbol"] == *s))
                .map(order_json)
                .collect();
            page(items, number("page-offset", 0), number("per-page", 100))
        }
        (_, rest) if rest.starts_with("orders/") => {
            let rest = &rest["orders/".len()..];
            match rest.strip_suffix("/dry-run") {
                Some(_) => dry_run(state),
                None => single_order(state, method, rest, request),
            }
        }
        _ => refusal(404, "not_found", "No such route"),
    }
}

/// Sends the order as it now is to whoever is subscribed, if a test asked for that.
fn announce_change(state: &State, id: &str) {
    if let Some(stream) = &state.push
        && let Some(order) = state.orders.iter().find(|o| o.id == id)
    {
        let message = json!({"type": "Order", "data": order_json(order), "timestamp": 1});
        stream
            .outbox
            .lock()
            .expect("outbox")
            .push_back(message.to_string());
    }
}

fn dry_run(state: &State) -> Reply {
    if state.refuse_dry_run {
        return Reply::json(
            422,
            json!({"error": {"code": "preflight_check_failure",
                "message": "Preflight checks failed",
                "errors": [{"code": "margin_check_failed",
                    "message": "Account has insufficient buying power."}]}})
            .to_string(),
        );
    }
    data(json!({
        "order": {"status": "Received"},
        "buying-power-effect": {"change-in-buying-power": "100.0"},
        "fee-calculation": {"total-fees": "0.02", "total-fees-effect": "Debit"},
        "warnings": [{"code": "tif_next_valid_session",
            "message": "Your order will begin working during next valid session."}]
    }))
}

fn create(state: &mut State, request: &RecordedRequest) -> Reply {
    let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
        return refusal(400, "parse_error", "The request body could not be read.");
    };
    state.order_bodies.push(body.clone());
    if state.refuse_create {
        state.refuse_create = false;
        return refusal(
            422,
            "margin_check_failed",
            "Account has insufficient buying power.",
        );
    }
    state.next_id += 1;
    let now = SystemClock.now_ms();
    let order = FakeOrder {
        id: state.next_id.to_string(),
        client_id: body["external-identifier"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        body,
        status: "Live".to_owned(),
        filled: "0".to_owned(),
        fills: Vec::new(),
        replacing: None,
        created_ms: now,
        updated_ms: now,
    };
    let mut order = order;
    match order.body["legs"][0]["symbol"].as_str() {
        Some(REJECTED_MARKET) => order.status = "Rejected".to_owned(),
        Some(FILLED_MARKET) => {
            let quantity = remaining(&order).to_string();
            order.status = "Filled".to_owned();
            order.filled.clone_from(&quantity);
            order.fills.push(FakeFill {
                id: "1".to_owned(),
                quantity,
                time_ms: now,
            });
        }
        _ => {}
    }
    // `Routed` is how a new order is first reported; it is `Live` a moment later.
    let mut shown = order_json(&order);
    shown["status"] = json!("Routed");
    let id = order.id.clone();
    state.orders.push(order);
    announce_change(state, &id);
    if let Some(status) = state.status_after_create.take() {
        refusal(status, "server_error", "internal server error")
    } else if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        Reply::Drop
    } else {
        Reply::json(
            201,
            json!({"data": {"order": shown, "warnings": []}, "context": "/fake"}).to_string(),
        )
    }
}

fn single_order(state: &mut State, method: &str, id: &str, request: &RecordedRequest) -> Reply {
    let Some(index) = state.orders.iter().position(|o| o.id == id) else {
        return refusal(404, "record_not_found", "Order not found");
    };
    match method {
        "GET" => data(order_json(&state.orders[index])),
        "DELETE" => {
            if !is_working(&state.orders[index].status) {
                return refusal(
                    422,
                    "cannot_update_order",
                    "the order could not be cancelled",
                );
            }
            // The scripted resting ticker cancels at once; the others are asked first.
            state.orders[index].status =
                if state.orders[index].body["legs"][0]["symbol"] == RESTING_MARKET {
                    "Cancelled"
                } else {
                    "Cancel Requested"
                }
                .to_owned();
            announce_change(state, id);
            data(order_json(&state.orders[index]))
        }
        "PATCH" => {
            let Ok(change) = serde_json::from_str::<Value>(&request.body) else {
                return refusal(400, "parse_error", "The request body could not be read.");
            };
            state.patch_bodies.push(change.clone());
            if state.orders[index].status != "Live" {
                return refusal(422, "cannot_update_order", "the order could not be edited");
            }
            state.next_id += 1;
            let now = SystemClock.now_ms();
            let mut new = state.orders[index].clone();
            new.id = state.next_id.to_string();
            new.filled = "0".to_owned();
            new.fills = Vec::new();
            new.created_ms = now;
            new.updated_ms = now;
            if let (Some(body), Some(change)) = (new.body.as_object_mut(), change.as_object()) {
                body.extend(change.clone());
            }
            state.orders[index].status = "Cancelled".to_owned();
            state.orders[index].replacing = Some(new.id.clone());
            let reply = order_json(&new);
            let new_id = new.id.clone();
            state.orders.push(new);
            announce_change(state, id);
            announce_change(state, &new_id);
            data(reply)
        }
        _ => refusal(404, "not_found", "No such route"),
    }
}

// ---- The account streamer ------------------------------------------------------------------------

/// A fake of the account streamer: accepts connections, checks the token of a `connect`, answers
/// heartbeats, then relays whatever a test pushes.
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
            url: format!("ws://{address}/"),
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

    /// Queues an `Order` message for every open connection.
    pub fn push_order(&self, order: &Value) {
        self.push_raw(&json!({"type": "Order", "data": order, "timestamp": 1}).to_string());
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
    let mut subscribed = false;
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
                    let action = request["action"].as_str().unwrap_or_default();
                    let signed = request["auth-token"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("Bearer eyJ"));
                    let reply = if signed {
                        subscribed = subscribed || action == "connect";
                        json!({"status": "ok", "action": action, "request-id": 1})
                    } else {
                        json!({"status": "error", "action": action, "message": "unauthorized"})
                    };
                    if socket
                        .send(tungstenite::Message::text(reply.to_string()))
                        .is_err()
                    {
                        return;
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

/// The fake REST API and streamer together, as the conformance suite drives them.
pub struct TastytradeExchange {
    pub rest: FakeTastytrade,
    pub stream: FakeStream,
}

impl TastytradeExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeTastytrade::start(),
            stream: FakeStream::start(),
        }
    }

    /// Announces on the streamer every order the REST calls create or change, as tastytrade does.
    pub fn announce_rest_changes(&self) {
        let stream = Arc::clone(&self.stream.inner);
        self.rest.with_state(|s| s.push = Some(stream));
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let order = self.rest.with_state(|s| {
            let order = s.orders.iter().find(|o| o.id == id).expect("a known order");
            let mut order = order.clone();
            order.status = tastytrade_status(status).to_owned();
            order.filled = filled.to_owned();
            // A late, older state lists only the fills it had.
            let mut left: Decimal = filled.parse().unwrap_or_default();
            order.fills.retain(|fill| {
                let size: Decimal = fill.quantity.parse().unwrap_or_default();
                let keep = size <= left;
                if keep {
                    left -= size;
                }
                keep
            });
            order_json(&order)
        });
        self.stream.push_order(&order);
    }
}

impl crate::testing::conformance::Exchange for TastytradeExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Tastytrade
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(ACCOUNT)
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
        OrderDraft {
            product: ProductId::new(MARKET),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: Decimal::TEN,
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
        // The order is already filled in the fake, so tastytrade's refusal is what it says.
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
