//! A stateful stand-in for the Fusion API, **constructed** from the published specification: it
//! has never been compared with the service. It checks the key of every request, keeps orders and
//! trades, and can be made to misbehave.

use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::descriptor::FIELD_API_KEY;
use super::signer::HEADER_KEY;
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};
use crate::time::{format_rfc3339_ms, parse_rfc3339_ms};

pub const API_KEY: &str = "bp-fusion-test-key-0000000000000000";
pub const MARKET: &str = "BTC-EUR";
/// Quoted in a coin, listed only when asked for by name.
pub const COIN_MARKET: &str = "ETH-BTC";
pub const BID: &str = "49990.00";
pub const ASK: &str = "50000.00";
const FEE_RATE: &str = "0.0025";

pub fn credentials() -> Credentials {
    Credentials::new().with(FIELD_API_KEY, API_KEY)
}

#[derive(Clone)]
pub struct FakeOrder {
    pub id: String,
    pub pair: String,
    pub side: String,
    pub kind: String,
    /// `new`, `partially-filled`, `filled`, `canceled` or `filled-and-canceled`.
    pub status: String,
    pub quantity: Option<String>,
    pub amount: Option<String>,
    pub limit_price: Option<String>,
    pub trigger_price: Option<String>,
    pub filled: Decimal,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Default)]
pub struct State {
    pub orders: Vec<FakeOrder>,
    pub trades: Vec<Value>,
    pub place_requests: usize,
    /// Rows per page of a list; 0 for all at once.
    pub page_size: usize,
    /// How far this exchange's clock is ahead of the computer's.
    pub clock_ahead_ms: i64,
    pub drop_reply_after_create: bool,
    pub refuse_create: bool,
    /// The next order gets a 422 saying an upstream error occurred, after being created.
    pub upstream_error_after_create: bool,
    pub rate_limit_next: usize,
    pub revoked: bool,
    /// The key has the Read scope only: whatever changes an order is answered 403.
    pub read_only: bool,
    /// Polls for changed orders still to be answered with a 503.
    pub fail_polls: usize,
    /// How often the order poll has come up: at first, and after each outage.
    pub connections: u64,
    poll_down: bool,
}

impl State {
    fn now(&self) -> i64 {
        SystemClock.now_ms() + self.clock_ahead_ms
    }
}

pub struct FakeFusion {
    server: MockServer,
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeFusion {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| answer(&mut lock(&shared), request));
        Self { server, state }
    }

    pub fn url(&self) -> &str {
        &self.server.url
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.server.requests()
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut lock(&self.state))
    }

    /// Changes an order at the exchange, as if it traded or was cancelled. A trade is added when
    /// the filled amount grows.
    pub fn set_order(&self, id: &str, status: &str, filled: &str) {
        self.with_state(|state| {
            let now = state.now();
            let filled = Decimal::from_str(filled).unwrap_or_default();
            let trade_id = format!("trade-{}", state.trades.len() + 1);
            let Some(order) = state.orders.iter_mut().find(|o| o.id == id) else {
                return;
            };
            if filled > order.filled {
                let size = filled - order.filled;
                let total = size * Decimal::from(50_000);
                state.trades.push(json!({
                    "id": trade_id, "orderId": id, "pair": order.pair, "side": order.side,
                    "price": ASK, "amount": size.to_string(), "total": total.to_string(),
                    "fee": {"amount": (total * fee_rate()).to_string(), "symbol": "EUR"},
                    "executedAt": format_rfc3339_ms(now),
                }));
                order.filled = filled;
            }
            order.status = status.to_owned();
            order.updated_ms = now;
        });
    }
}

fn fee_rate() -> Decimal {
    Decimal::from_str(FEE_RATE).unwrap_or_default()
}

fn error(status: u16, code: &str, title: &str) -> Reply {
    Reply::json(
        status,
        json!({"errors": [{"code": code, "status": status, "title": title}]}).to_string(),
    )
}

fn ok(body: &Value) -> Reply {
    Reply::json(200, body.to_string())
}

fn param<'a>(request: &'a RecordedRequest, name: &str) -> Option<&'a str> {
    request
        .query()
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

fn order_json(order: &FakeOrder) -> Value {
    let filled_amount = order.filled * Decimal::from(50_000);
    json!({
        "id": order.id,
        "pair": order.pair,
        "side": order.side,
        "type": order.kind,
        "status": order.status,
        "pricedIn": if order.amount.is_some() { "EUR" } else { "BTC" },
        "quantity": order.quantity,
        "amount": order.amount,
        "limitPrice": order.limit_price,
        "triggerPrice": order.trigger_price,
        "filledQuantity": order.filled.to_string(),
        "filledAmount": filled_amount.to_string(),
        "filledAveragePrice": (order.filled > Decimal::ZERO).then_some(ASK),
        "fee": (order.filled > Decimal::ZERO).then(|| json!({
            "amount": (filled_amount * fee_rate()).to_string(), "currency": "EUR",
        })),
        "timeInForce": if order.kind == "Market" { "IOC" } else { "GTC" },
        "createdAt": format_rfc3339_ms(order.created_ms),
        "updatedAt": format_rfc3339_ms(order.updated_ms),
        "endTime": null,
    })
}

fn page(state: &State, request: &RecordedRequest, rows: Vec<Value>) -> Reply {
    let from = param(request, "cursor")
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(0);
    let size = match state.page_size {
        0 => rows.len(),
        size => size,
    };
    let next = (from + size < rows.len()).then(|| (from + size).to_string());
    let data: Vec<Value> = rows.into_iter().skip(from).take(size).collect();
    ok(&json!({
        "data": data,
        "meta": {"limit": size, "hasNextPage": next.is_some(), "nextCursor": next},
    }))
}

fn answer(state: &mut State, request: &RecordedRequest) -> Reply {
    let path = request.path().to_owned();
    let get = request.method == "GET";
    // Counted before anything can turn it away: every attempt that reached the exchange.
    if request.method == "POST" && path == "/v1/account/orders" {
        state.place_requests += 1;
    }
    if state.revoked || request.header(HEADER_KEY) != Some(API_KEY) {
        return error(401, "unauthorized", "Credentials / Access token wrong");
    }
    if state.read_only && !get {
        return error(403, "FORBIDDEN", "Forbidden");
    }
    if state.rate_limit_next > 0 {
        state.rate_limit_next -= 1;
        return error(429, "rate_limit", "Too many requests").with_header("Retry-After", "0");
    }
    if get && path == "/v1/time" {
        return ok(&json!({"epochMs": state.now(), "iso": format_rfc3339_ms(state.now())}));
    }
    if get && path == "/v1/account" {
        return ok(&json!({
            "tradedVolume30d": "0",
            "currentTier": {"name": "Level 1", "fee": FEE_RATE, "feeMode": "Percentage"},
            "nextTier": null,
        }));
    }
    if get && path == "/v1/account/balances" {
        return ok(&json!([
            {"symbol": "EUR", "available": "10000.00", "locked": "0"},
            {"symbol": "BTC", "available": "0.4", "locked": "0.1"},
        ]));
    }
    if get && path == "/v1/pairs" {
        let pair = json!({
            "pair": MARKET, "baseAsset": "BTC", "quoteAsset": "EUR",
            "tickSize": "0.01", "sizeIncrement": "0.000001", "amountIncrement": "0.01",
            "minOrderAmount": "1.00", "maxOrderSize": "20", "maxOrderAmount": null,
        });
        if param(request, "pair") == Some(COIN_MARKET) {
            return ok(&json!([{
                "pair": COIN_MARKET, "baseAsset": "ETH", "quoteAsset": "BTC",
                "tickSize": "0.00001", "sizeIncrement": "0.0001",
                "amountIncrement": "0.00000001", "minOrderAmount": "0.0001",
            }]));
        }
        let listed = param(request, "pair").is_none_or(|wanted| wanted == MARKET);
        return ok(&json!(if listed { vec![pair] } else { Vec::new() }));
    }
    if get && path == format!("/v1/orderbook/{MARKET}") {
        return ok(&json!({
            "pair": MARKET, "timestamp": format_rfc3339_ms(state.now()),
            "bids": [{"price": BID, "quantity": "5", "totalQuantity": "5"}],
            "asks": [{"price": ASK, "quantity": "5", "totalQuantity": "5"}],
        }));
    }
    if get && path == format!("/v1/orderbook/{COIN_MARKET}") {
        return ok(&json!({
            "pair": COIN_MARKET, "timestamp": format_rfc3339_ms(state.now()),
            "bids": [{"price": "0.04990", "quantity": "5", "totalQuantity": "5"}],
            "asks": [{"price": "0.05000", "quantity": "5", "totalQuantity": "5"}],
        }));
    }
    if request.method == "POST" && path == "/v1/account/orders" {
        return create(state, request);
    }
    if get && path == "/v1/account/orders" {
        return list(state, request);
    }
    if get && path == "/v1/account/trades" {
        let wanted = |key: &str, name: &str, row: &Value| {
            param(request, name).is_none_or(|value| row[key] == value)
        };
        let rows: Vec<Value> = state
            .trades
            .iter()
            .filter(|row| wanted("orderId", "orderId", row) && wanted("pair", "pair", row))
            .filter(|row| {
                let at = row["executedAt"].as_str().and_then(parse_rfc3339_ms);
                param(request, "startTime")
                    .and_then(|s| s.parse::<i64>().ok())
                    .is_none_or(|from| at.is_some_and(|at| at >= from * 1000))
            })
            .rev()
            .cloned()
            .collect();
        return page(state, request, rows);
    }
    if let Some(id) = path.strip_prefix("/v1/account/orders/") {
        let Some(at) = state.orders.iter().position(|o| o.id == id) else {
            return error(404, "ORDER_NOT_FOUND", "Order not found");
        };
        if get {
            return ok(&order_json(&state.orders[at]));
        }
        if request.method == "DELETE" {
            if !matches!(state.orders[at].status.as_str(), "new" | "partially-filled") {
                return error(409, "ORDER_NOT_CANCELABLE", "The order is already final");
            }
            let now = state.now();
            let order = &mut state.orders[at];
            order.status = if order.filled > Decimal::ZERO {
                "filled-and-canceled".to_owned()
            } else {
                "canceled".to_owned()
            };
            order.updated_ms = now;
            return ok(&order_json(order));
        }
    }
    error(404, "NOT_FOUND", "Not found")
}

fn create(state: &mut State, request: &RecordedRequest) -> Reply {
    let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
        return error(400, "VALIDATION_ERROR", "Body is not JSON");
    };
    if std::mem::take(&mut state.refuse_create) {
        return error(422, "ORDER_CREATION_ERROR", "Insufficient balance");
    }
    let text = |key: &str| body[key].as_str().map(str::to_owned);
    let now = state.now();
    let order = FakeOrder {
        id: format!("00000000-0000-4000-8000-{:012}", state.orders.len() + 1),
        pair: text("pair").unwrap_or_default(),
        side: text("side").unwrap_or_default(),
        kind: text("type").unwrap_or_default(),
        status: "new".to_owned(),
        quantity: text("quantity"),
        amount: text("amount"),
        limit_price: text("limitPrice"),
        trigger_price: text("triggerPrice"),
        filled: Decimal::ZERO,
        created_ms: now,
        updated_ms: now,
    };
    let answer = order_json(&order);
    state.orders.push(order);
    if std::mem::take(&mut state.drop_reply_after_create) {
        return Reply::Drop;
    }
    if std::mem::take(&mut state.upstream_error_after_create) {
        return error(
            422,
            "ORDER_CREATION_ERROR",
            "An upstream error occurred. Please try again.",
        );
    }
    Reply::json(202, answer.to_string())
}

fn list(state: &mut State, request: &RecordedRequest) -> Reply {
    let status = param(request, "status");
    // The order poll, and only it, asks by time alone.
    if status.is_none() && param(request, "pair").is_none() {
        if state.fail_polls > 0 {
            state.fail_polls -= 1;
            state.poll_down = true;
            return error(503, "unavailable", "Service unavailable")
                .with_header("Retry-After", "0");
        }
        if state.connections == 0 || std::mem::take(&mut state.poll_down) {
            state.connections += 1;
        }
    }
    let open = |o: &FakeOrder| matches!(o.status.as_str(), "new" | "partially-filled");
    let rows: Vec<Value> = state
        .orders
        .iter()
        .filter(|o| match status {
            Some("open") => open(o),
            Some("closed") => !open(o),
            _ => true,
        })
        .filter(|o| param(request, "pair").is_none_or(|wanted| o.pair == wanted))
        .filter(|o| {
            param(request, "startTime")
                .and_then(|s| s.parse::<i64>().ok())
                .is_none_or(|from| o.updated_ms >= from * 1000)
        })
        .rev()
        .map(order_json)
        .collect();
    page(state, request, rows)
}

/// The fake behind the shared conformance scenarios.
pub struct BitpandaExchange {
    pub rest: FakeFusion,
}

impl BitpandaExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeFusion::start(),
        }
    }
}

impl crate::testing::conformance::Exchange for BitpandaExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Bitpanda
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        use crate::adapter::Broker as _;
        // The connection names the account from the key; ask one.
        super::Bitpanda
            .connect(&credentials(), &self.env(Arc::new(SystemClock)))
            .map(|c| c.session().accounts[0].id.clone())
            .unwrap_or_default()
    }

    fn env(&self, clock: Arc<dyn Clock>) -> crate::adapter::Env {
        crate::adapter::Env::default()
            .with_clock(clock)
            .with_loopback_base_url(self.rest.url())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(Duration::from_millis(2))
    }

    fn draft(&self) -> crate::model::types::OrderDraft {
        use crate::model::types::{OrderDraft, OrderKind, ProductId, Side, TimeInForce};
        // 0.001 BTC at 50000 is 50 euros: above the 1 euro minimum, within the balance.
        OrderDraft {
            product: ProductId::new(MARKET),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: Decimal::new(1, 3),
                price: Decimal::from(50_000),
                tif: TimeInForce::GoodTilCancelled,
                post_only: false,
            },
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn off_increment_draft(&self) -> crate::model::types::OrderDraft {
        use crate::model::types::OrderKind;
        let mut draft = self.draft();
        if let OrderKind::Limit { price, .. } = &mut draft.kind {
            *price = Decimal::new(50_000_005, 3);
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
        self.rest.with_state(|s| s.place_requests)
    }

    fn order_ids(&self) -> Vec<String> {
        self.rest
            .with_state(|s| s.orders.iter().map(|o| o.id.clone()).collect())
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, _announce: bool) {
        // Nothing is pushed: the next poll sees it, announced or not.
        let filled_any = Decimal::from_str(filled).is_ok_and(|f| f > Decimal::ZERO);
        let status = match status {
            "OPEN" if filled_any => "partially-filled",
            "OPEN" => "new",
            "FILLED" => "filled",
            "CANCELLED" if filled_any => "filled-and-canceled",
            "CANCELLED" => "canceled",
            other => other,
        };
        self.rest.set_order(id, status, filled);
    }

    fn announce_again(&self, _id: &str, _status: &str, _filled: &str) {
        // Every poll repeats what it overlaps with the last.
    }

    fn cancel_will_fail_because_filled(&self) {
        // The order is already filled in the fake, so the cancel is refused.
    }

    fn drop_stream(&self) {
        // Three answers: one poll's read and its two repeats.
        self.rest.with_state(|s| s.fail_polls = 3);
    }

    fn stream_connections(&self) -> u64 {
        self.rest.with_state(|s| s.connections)
    }

    fn revoke_key(&self) {
        self.rest.with_state(|s| s.revoked = true);
    }

    fn rate_limit_next(&self, requests: usize) {
        self.rest.with_state(|s| s.rate_limit_next = requests);
    }
}
