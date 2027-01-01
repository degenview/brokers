//! A stateful stand-in for Robinhood's Crypto Trading API, **constructed** from the published
//! specification: it has never been compared with the service. It checks every request's
//! signature, keeps orders, and can be made to misbehave.

use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::descriptor::{FIELD_API_KEY, FIELD_PRIVATE_KEY};
use super::signer::{HEADER_KEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, message};
use super::stream::POLL_PAGE;
use super::wire::iso_time;
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "rh-api-00000000-0000-4000-8000-000000000000";
pub const ACCOUNT: &str = "811000000001";
pub const MARKET: &str = "BTC-USD";
const SEED: [u8; 32] = [9; 32];
const BID: &str = "49990.00";
const ASK: &str = "50000.00";
const FEE_RATIO: &str = "0.0085";

/// The private key of the fake account, as Robinhood's script would print it.
pub fn private_key() -> String {
    STANDARD.encode(SEED)
}

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_PRIVATE_KEY, private_key())
}

#[derive(Clone)]
pub struct FakeOrder {
    pub id: String,
    pub client_id: String,
    pub side: String,
    pub kind: String,
    pub config: Value,
    /// `open`, `partially_filled`, `filled`, `canceled` or `failed`.
    pub state: String,
    pub executions: Vec<Value>,
    pub filled: Decimal,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Default)]
pub struct State {
    /// The account reports a fee tier (version 2 of the API).
    pub fee_tiers: bool,
    pub orders: Vec<FakeOrder>,
    pub place_requests: usize,
    pub refused_signatures: usize,
    /// The account may only sell.
    pub account_sell_only: bool,
    /// Version 2's lists leave the orders out, as if only version 1 knew them.
    pub hidden_from_v2: bool,
    /// Backup withholding applies to the account.
    pub tax_withholding: bool,
    /// The key may not place orders with fee tiers.
    pub forbid_fee_tier_orders: bool,
    /// Orders per page of a list; 0 for all at once.
    pub page_size: usize,
    /// Rows added as they are to every order list that asks for no state.
    pub odd_rows: Vec<Value>,
    pub drop_reply_after_create: bool,
    pub refuse_create: bool,
    pub rate_limit_next: usize,
    pub revoked: bool,
    /// Polls for changed orders still to be answered with a 503.
    pub fail_polls: usize,
    /// How often the order poll has come up: at first, and after each outage.
    pub connections: u64,
    poll_down: bool,
}

pub struct FakeRobinhood {
    server: MockServer,
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeRobinhood {
    pub fn start(fee_tiers: bool) -> Self {
        let state = Arc::new(Mutex::new(State {
            fee_tiers,
            ..State::default()
        }));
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

    /// Changes an order at the exchange, as if it traded or was cancelled. An execution is added
    /// when the filled amount grows.
    pub fn set_order(&self, id: &str, status: &str, filled: &str) {
        self.with_state(|state| {
            let now = SystemClock.now_ms();
            let filled = Decimal::from_str(filled).unwrap_or_default();
            let Some(order) = state.orders.iter_mut().find(|o| o.id == id) else {
                return;
            };
            if filled > order.filled {
                order.executions.push(json!({
                    "effective_price": ASK,
                    "quantity": (filled - order.filled).normalize().to_string(),
                    "timestamp": iso_time(now),
                }));
                order.filled = filled;
            }
            order.state = match status {
                "FILLED" => "filled",
                "CANCELLED" => "canceled",
                "FAILED" => "failed",
                _ if order.filled > Decimal::ZERO => "partially_filled",
                _ => "open",
            }
            .to_owned();
            order.updated_ms = now;
        });
    }
}

fn error(status: u16, detail: &str) -> Reply {
    let kind = if status == 400 {
        "validation_error"
    } else {
        "client_error"
    };
    Reply::json(
        status,
        json!({"type": kind, "errors": [{"attr": null, "detail": detail}]}).to_string(),
    )
}

fn ok(body: &Value) -> Reply {
    Reply::json(200, body.to_string())
}

fn page(results: Vec<Value>) -> Reply {
    ok(&json!({"next": null, "previous": null, "results": results}))
}

/// Whether the request is signed by the fake account's key.
fn authentic(request: &RecordedRequest) -> bool {
    let header = |name: &str| request.header(name).unwrap_or_default();
    let timestamp = header(HEADER_TIMESTAMP);
    let fresh = timestamp
        .parse::<i64>()
        .is_ok_and(|at| (SystemClock.now_ms() / 1000 - at).abs() < 180);
    let signed = message(
        header(HEADER_KEY),
        timestamp,
        &request.target,
        "",
        &request.method,
        &request.body,
    );
    let Ok(pair) = Ed25519KeyPair::from_seed_unchecked(&SEED) else {
        return false;
    };
    fresh
        && header(HEADER_KEY) == API_KEY
        && STANDARD
            .decode(header(HEADER_SIGNATURE))
            .is_ok_and(|signature| {
                UnparsedPublicKey::new(&ED25519, pair.public_key().as_ref())
                    .verify(signed.as_bytes(), &signature)
                    .is_ok()
            })
}

fn param<'a>(request: &'a RecordedRequest, name: &str) -> Option<&'a str> {
    request
        .query()
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

fn order_json(state: &State, order: &FakeOrder) -> Value {
    let mut value = json!({
        "id": order.id,
        "account_number": ACCOUNT,
        "symbol": MARKET,
        "client_order_id": order.client_id,
        "side": order.side,
        "type": order.kind,
        "state": order.state,
        "executions": order.executions,
        "average_price": if order.filled > Decimal::ZERO { json!(50000.0) } else { Value::Null },
        "filled_asset_quantity": order.filled.to_string().parse::<f64>().unwrap_or(0.0),
        "created_at": iso_time(order.created_ms),
        "updated_at": iso_time(order.updated_ms),
    });
    value[format!("{}_order_config", order.kind)] = order.config.clone();
    if state.fee_tiers {
        let fee =
            order.filled * Decimal::from(50_000) * Decimal::from_str(FEE_RATIO).unwrap_or_default();
        value["fee_charged"] = json!(fee.to_string().parse::<f64>().unwrap_or(0.0));
    }
    value
}

fn pair_json(fee_tiers: bool) -> Value {
    let mut pair = json!({
        "symbol": MARKET, "asset_code": "BTC", "quote_code": "USD",
        "asset_increment": "0.000001", "quote_increment": "0.01",
        "max_order_size": "20", "status": "tradable",
    });
    if fee_tiers {
        pair["min_order_amount"] = json!("1");
        pair["is_api_tradable"] = json!(true);
    } else {
        pair["min_order_size"] = json!("0.000001");
    }
    pair
}

fn answer(state: &mut State, request: &RecordedRequest) -> Reply {
    if !authentic(request) {
        state.refused_signatures += 1;
        return error(401, "The signature is invalid.");
    }
    if state.revoked {
        return error(401, "API credential is disabled.");
    }
    // Counted before anything can turn it away: every attempt that reached the exchange.
    if request.method == "POST" && request.path().ends_with("/orders/") {
        state.place_requests += 1;
    }
    if state.rate_limit_next > 0 {
        state.rate_limit_next -= 1;
        return error(429, "Request was throttled.").with_header("Retry-After", "0");
    }
    let path = request.path().to_owned();
    let get = request.method == "GET";
    let fee = state.fee_tiers;
    // Version 1 has its own paths for markets, prices, placing and cancelling. An account without
    // fee tiers has only those; one with fee tiers may use either.
    let version = if fee && !path.starts_with("/api/v1/") {
        "v2"
    } else {
        "v1"
    };
    let fee_path = version == "v2";
    let marketdata = format!("/api/{version}/crypto/marketdata/");
    let trading = format!("/api/{version}/crypto/trading/");
    let estimate = if fee_path {
        format!("{trading}estimated_price/")
    } else {
        format!("{marketdata}estimated_price/")
    };

    if get && path == "/api/v2/crypto/trading/accounts/" {
        let status = if fee {
            json!({"fee_ratio": 0.0085, "thirty_day_volume": 0.0})
        } else {
            Value::Null
        };
        let standing = if state.account_sell_only {
            "sell_only"
        } else {
            "active"
        };
        return page(vec![json!({
            "account_number": ACCOUNT, "status": standing, "buying_power": "10000.00",
            "buying_power_currency": "USD", "account_type": "individual",
            "is_api_tradable": true, "fee_tier_status": status,
            "is_subject_to_tax_withholding": state.tax_withholding,
        })]);
    }
    if get && path == "/api/v2/crypto/trading/holdings/" {
        if param(request, "account_number") != Some(ACCOUNT) {
            return error(400, "account_number is required.");
        }
        return page(vec![json!({
            "account_number": ACCOUNT, "asset_code": "BTC",
            "total_quantity": "0.5", "quantity_available_for_trading": "0.4",
        })]);
    }
    if get && path == format!("{trading}trading_pairs/") {
        return page(vec![pair_json(fee_path)]);
    }
    if get && path == format!("{marketdata}best_bid_ask/") {
        let row = if fee_path {
            json!({"symbol": MARKET, "bid": 49990.0, "ask": 50000.0})
        } else {
            json!({
                "symbol": MARKET, "price": 49995.0,
                "bid_inclusive_of_sell_spread": 49990.0, "ask_inclusive_of_buy_spread": 50000.0,
                "timestamp": iso_time(SystemClock.now_ms()),
            })
        };
        return ok(&json!({"results": [row]}));
    }
    if get && path == estimate {
        let side = param(request, "side").unwrap_or_default();
        let row = if fee_path {
            let size = param(request, "quantity")
                .and_then(|text| Decimal::from_str(text).ok())
                .unwrap_or_default();
            let value = size * Decimal::from(if side == "bid" { 49_990 } else { 50_000 });
            let charge = (value * Decimal::new(85, 4)).round_dp(2);
            json!({
                "symbol": MARKET, "side": side, "bid": BID, "ask": ASK,
                "fee_ratio": 0.0085, "est_fee": charge.to_string(),
                "est_total_cost": (value + charge).to_string(),
                "est_total_credit": (value - charge).to_string(),
            })
        } else {
            json!({
                "symbol": MARKET, "side": side,
                "bid_inclusive_of_sell_spread": 49990.0, "ask_inclusive_of_buy_spread": 50000.0,
            })
        };
        return ok(&json!({"results": [row]}));
    }
    if path == format!("{trading}orders/") && !get {
        if fee_path && state.forbid_fee_tier_orders {
            return error(403, "You do not have permission to perform this action.");
        }
        return create(state, request, fee_path);
    }
    if get && path == "/api/v1/crypto/trading/orders/" {
        return list(state, request);
    }
    if get && path == "/api/v2/crypto/trading/orders/" {
        return list(state, request);
    }
    if get && let Some(rest) = path.strip_prefix("/api/v2/crypto/trading/orders/") {
        let id = rest.trim_end_matches('/');
        return match state.orders.iter().find(|o| o.id == id) {
            Some(order) => ok(&order_json(state, order)),
            None => error(404, "Not found."),
        };
    }
    if let Some(id) = path
        .strip_prefix(&format!("{trading}orders/"))
        .and_then(|rest| rest.strip_suffix("/cancel/"))
    {
        let Some(at) = state.orders.iter().position(|o| o.id == id) else {
            return error(404, "Not found.");
        };
        if !matches!(state.orders[at].state.as_str(), "open" | "partially_filled") {
            return error(400, "Order is not in a cancelable state.");
        }
        state.orders[at].state = "canceled".to_owned();
        state.orders[at].updated_ms = SystemClock.now_ms();
        return if fee {
            ok(&order_json(state, &state.orders[at]))
        } else {
            Reply::Respond {
                status: 200,
                headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                body: format!("Cancel request was submitted for order {id}"),
                delay: None,
            }
        };
    }
    error(404, "Not found.")
}

fn create(state: &mut State, request: &RecordedRequest, fee_path: bool) -> Reply {
    if fee_path && param(request, "account_number") != Some(ACCOUNT) {
        return error(400, "account_number is required.");
    }
    let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
        return error(400, "Body is not JSON.");
    };
    if std::mem::take(&mut state.refuse_create) {
        return error(400, "Insufficient buying power.");
    }
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_owned();
    let kind = text("type");
    // Version 1's limit order has no time in force, and the specification names no other field.
    if !fee_path && kind == "limit" && !body["limit_order_config"]["time_in_force"].is_null() {
        return error(400, "limit_order_config.time_in_force: Unexpected field.");
    }
    let now = SystemClock.now_ms();
    let order = FakeOrder {
        id: format!("00000000-0000-4000-8000-{:012}", state.orders.len() + 1),
        client_id: text("client_order_id"),
        side: text("side"),
        config: body[format!("{kind}_order_config")].clone(),
        kind,
        state: "open".to_owned(),
        executions: Vec::new(),
        filled: Decimal::ZERO,
        created_ms: now,
        updated_ms: now,
    };
    let answer = order_json(state, &order);
    state.orders.push(order);
    if std::mem::take(&mut state.drop_reply_after_create) {
        return Reply::Drop;
    }
    Reply::json(201, answer.to_string())
}

fn list(state: &mut State, request: &RecordedRequest) -> Reply {
    // Version 1's list takes no account.
    let version_2 = request.path().starts_with("/api/v2/");
    if version_2 && param(request, "account_number") != Some(ACCOUNT) {
        return error(400, "account_number is required.");
    }
    // The order poll, and only it, asks for pages of this size.
    if param(request, "limit") == Some(POLL_PAGE) && param(request, "updated_at_start").is_some() {
        if state.fail_polls > 0 {
            state.fail_polls -= 1;
            state.poll_down = true;
            return error(503, "Service unavailable.").with_header("Retry-After", "0");
        }
        if state.connections == 0 || std::mem::take(&mut state.poll_down) {
            state.connections += 1;
        }
    }
    let after = |key: &str, at: i64| {
        param(request, key)
            .and_then(|text| super::wire::time_ms(&text.replace("%3A", ":")))
            .is_none_or(|from| at >= from)
    };
    let rows = state
        .orders
        .iter()
        .filter(|_| !(version_2 && state.hidden_from_v2))
        .filter(|o| param(request, "state").is_none_or(|wanted| o.state == wanted))
        .filter(|_| param(request, "symbol").is_none_or(|wanted| wanted == MARKET))
        .filter(|o| after("created_at_start", o.created_ms))
        .filter(|o| after("updated_at_start", o.updated_ms))
        .rev()
        .map(|o| {
            let mut row = order_json(state, o);
            // Version 1 states no fee.
            if let (false, Some(row)) = (version_2, row.as_object_mut()) {
                row.remove("fee_charged");
            }
            row
        });
    let odd = state
        .odd_rows
        .iter()
        .filter(|_| param(request, "state").is_none())
        .cloned();
    let rows: Vec<Value> = rows.chain(odd).collect();
    let from = param(request, "cursor")
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(0);
    let size = match state.page_size {
        0 => rows.len(),
        size => size,
    };
    let next = (from + size < rows.len())
        .then(|| format!("https://fake{}?cursor={}", request.path(), from + size));
    let results: Vec<Value> = rows.into_iter().skip(from).take(size).collect();
    ok(&json!({"next": next, "previous": null, "results": results}))
}

/// The fake behind the shared conformance scenarios.
pub struct RobinhoodExchange {
    pub rest: FakeRobinhood,
}

impl RobinhoodExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeRobinhood::start(true),
        }
    }

    pub fn start_without_fee_tiers() -> Self {
        Self {
            rest: FakeRobinhood::start(false),
        }
    }
}

impl crate::testing::conformance::Exchange for RobinhoodExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Robinhood
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(ACCOUNT)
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
        // 0.001 BTC at 50000 is 50 dollars: above the 1 dollar minimum, within the buying power.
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
