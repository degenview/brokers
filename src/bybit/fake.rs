//! A stateful stand-in for Bybit's v5 spot REST API and private account stream, for tests. It
//! keeps orders and executions, checks the key, the timestamp and the signature of every private
//! request the way Bybit does, honours the requests this crate makes and replies in the shapes of
//! the published specification (bybit-exchange/docs, v5). Behaviour switches let a test model the
//! failures that matter: an order accepted whose reply is lost, a refusal, a rate limit, a revoked
//! key, a classic account.
//!
//! The shapes are **constructed from the specification, not captured from the live service.**

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signer::{BybitSigner, RECV_WINDOW_MS};
use super::{FIELD_API_KEY, FIELD_SECRET_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "fakeBybitKey0123456789";
pub const SECRET_KEY: &str = "fakeBybitSecret-ZYXWVUTSRQPONMLKJIHGFEDCBA9876543210";
/// The account every fake belongs to.
pub const UID: i64 = 24_617_703;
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
    pub link_id: String,
    pub side: String,
    pub kind: String,
    pub tif: String,
    pub price: String,
    pub quantity: String,
    pub status: String,
    pub executed: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// `Stop` (a spot conditional order), `tpslOrder` (a spot TP/SL order) or empty (ordinary).
    pub stop_type: String,
    /// `baseCoin` or `quoteCoin` for a market order on a unified account, else empty: what the
    /// order lists echo of the request's `marketUnit` (and of Bybit's default when it had none).
    pub market_unit: String,
}

/// Where the REST fake announces what it changes: the fake stream's queue. Bybit pushes an order
/// message on `order.spot` for every change of an order, whatever caused it (a REST call included).
pub struct PushSink(Arc<StreamInner>);

impl PushSink {
    fn announce(&self, order: &FakeOrder) {
        let mut row = order_json(order);
        row["category"] = json!("spot");
        push_message(&self.0, &row);
    }
}

impl FakeOrder {
    fn is_open(&self) -> bool {
        matches!(
            self.status.as_str(),
            "New" | "PartiallyFilled" | "Untriggered"
        )
    }

    /// The `orderFilter` a cancel must carry to reach this order, as Bybit looks for orders.
    fn cancel_filter(&self) -> &'static str {
        match self.stop_type.as_str() {
            "" => "Order",
            "tpslOrder" => "tpslOrder",
            _ => "StopOrder",
        }
    }

    /// Whether Bybit keeps the order out of a unified account's plain order history.
    fn hidden_from_history(&self) -> bool {
        matches!(
            self.status.as_str(),
            "Cancelled" | "Rejected" | "Deactivated"
        )
    }
}

#[derive(Clone, Debug)]
pub struct FakeTrade {
    pub id: i64,
    pub order_id: i64,
    pub symbol: String,
    pub price: String,
    pub quantity: String,
    pub fee_currency: String,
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
    /// Answer the next N requests with the rate-limit code.
    pub rate_limit_next: usize,
    /// Answer every private request as a revoked key would.
    pub revoked: bool,
    /// The key may read but not trade.
    pub view_only_key: bool,
    /// The key may withdraw (it should not).
    pub can_withdraw: bool,
    /// The account is a classic one (balances in the `SPOT` wallet, no market order units).
    pub classic: bool,
    /// Create the next order, then answer it with this HTTP status instead of success.
    pub status_after_create: Option<u16>,
    /// Answer the next order write with this status, doing nothing.
    pub status_for_next_write: Option<u16>,
    /// Refuse every cancel as "order does not exist", whatever the order is.
    pub cancel_refused: bool,
    /// Announce each order the REST calls create, amend or cancel on the fake stream, as Bybit
    /// does. Set by [`BybitExchange::announce_rest_changes`].
    pub push_sink: Option<PushSink>,
    /// How far Bybit's clock is ahead of this computer's.
    pub clock_skew_ms: i64,
    /// Refuse a timestamp outside the receive window, as Bybit does. Off by default: the
    /// conformance suite drives the connection with a clock it moves by hand, which Bybit's own
    /// clock does not follow.
    pub enforce_window: bool,
    /// The account has positions or orders that use margin (a unified account's initial margin is
    /// not zero).
    pub margin_in_use: bool,
    /// The unified wallet states `availableToWithdraw` (the balance less what orders lock and less
    /// a reserve of 10% of it); off, it leaves the field empty.
    pub reports_withdrawable: bool,
    /// Serve the market list and the prices as Bybit's live service answered them (the files in
    /// `fixtures/`): BTCUSDT with its real rules, USDTBRL with no book, other markets unknown.
    pub live_market_data: bool,
    /// Answer these paths (`/v5/order/history`...) with a success that carries no `list` at all.
    pub omit_lists: Vec<String>,
    /// Fees are paid in this coin.
    pub fee_currency: String,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
    /// The `X-BAPI-TIMESTAMP` of every signed request.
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
            classic: false,
            status_after_create: None,
            status_for_next_write: None,
            cancel_refused: false,
            push_sink: None,
            clock_skew_ms: 0,
            enforce_window: false,
            margin_in_use: false,
            reports_withdrawable: false,
            omit_lists: Vec::new(),
            live_market_data: false,
            fee_currency: "BTC".to_owned(),
            requests_seen: Vec::new(),
            timestamps_seen: Vec::new(),
        }
    }
}

pub struct FakeBybit {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn order_json(order: &FakeOrder) -> Value {
    let executed: Decimal = order.executed.parse().unwrap_or_default();
    let price: Decimal = order.price.parse().unwrap_or_default();
    let (value, average) = if executed > Decimal::ZERO {
        ((executed * price).to_string(), order.price.clone())
    } else {
        ("0".to_owned(), String::new())
    };
    json!({
        "orderId": order.id.to_string(), "orderLinkId": order.link_id, "blockTradeId": "",
        "symbol": order.symbol, "price": order.price, "qty": order.quantity, "side": order.side,
        "isLeverage": "0", "positionIdx": 0, "orderStatus": order.status,
        "cancelType": if order.status == "Cancelled" { "CancelByUser" } else { "UNKNOWN" },
        "rejectReason": "EC_NoError", "avgPrice": average,
        "leavesQty": (order.quantity.parse::<Decimal>().unwrap_or_default() - executed).to_string(),
        "leavesValue": "0", "cumExecQty": order.executed, "cumExecValue": value,
        "cumExecFee": "0", "timeInForce": order.tif, "orderType": order.kind,
        "stopOrderType": order.stop_type, "orderIv": "", "marketUnit": order.market_unit,
        "triggerPrice": if order.stop_type.is_empty() { "0.00" } else { "85000.00" },
        "takeProfit": "", "stopLoss": "", "createdTime": order.created_ms.to_string(),
        "updatedTime": order.updated_ms.to_string()
    })
}

fn trade_json(trade: &FakeTrade, orders: &[FakeOrder]) -> Value {
    let order = orders.iter().find(|o| o.id == trade.order_id);
    let side = order.map_or("Buy", |o| o.side.as_str());
    let link = order.map_or("", |o| o.link_id.as_str());
    json!({
        "symbol": trade.symbol, "orderId": trade.order_id.to_string(), "orderLinkId": link,
        "side": side, "orderPrice": trade.price, "orderQty": trade.quantity,
        "execFee": "0.000001", "execId": format!("exec-{}", trade.id),
        "execPrice": trade.price, "execQty": trade.quantity, "execType": "Trade",
        "execValue": "0", "execTime": trade.time_ms.to_string(), "feeCurrency": trade.fee_currency,
        "isMaker": true, "feeRate": "0.001", "tradeIv": "", "markIv": "", "markPrice": "",
        "indexPrice": "", "underlyingPrice": "", "blockTradeId": "", "closedSize": "",
        "seq": trade.id
    })
}

/// What a conformance scenario calls a status, in Bybit's words.
fn bybit_status(status: &str, filled: &str) -> &'static str {
    match status {
        "FILLED" | "Filled" => "Filled",
        "CANCELLED" | "CANCELED" | "Cancelled" => "Cancelled",
        _ if filled.parse::<Decimal>().unwrap_or_default() > Decimal::ZERO => "PartiallyFilled",
        _ => "New",
    }
}

impl FakeBybit {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            state
                .requests_seen
                .push(format!("{} {}", request.method, request.path()));
            if state.revoked && !is_public(request.path()) {
                // As Bybit's testnet answered an unknown key (read 2026-12-22): a GET of an order
                // or account endpoint is HTTP 401 with no body at all, while the key information
                // and every POST are 200 with the code.
                if request.method == "GET" && request.path() != "/v5/user/query-api" {
                    return Reply::json(401, "");
                }
                return refusal(10003, "API key is invalid.");
            }
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                return refusal(10006, "Too many visits. Exceeded the API Rate Limit.");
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
    /// stream. Adds an execution when the filled amount grows.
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
            state.orders[index].status = bybit_status(status, filled).to_owned();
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
                    fee_currency: state.fee_currency.clone(),
                    time_ms: SystemClock.now_ms() + trade_id,
                };
                state.trades.push(trade);
            }
        });
    }

    /// Puts an order that waits for its trigger on the exchange (`Stop`, a spot conditional order,
    /// or `tpslOrder`, a spot TP/SL order). Returns its id.
    pub fn add_conditional(&self, stop_type: &str) -> String {
        self.with_state(|state| {
            state.next_id += 1;
            let now = SystemClock.now_ms();
            let id = state.next_id;
            state.orders.push(FakeOrder {
                id,
                symbol: MARKET.to_owned(),
                link_id: String::new(),
                side: "Sell".to_owned(),
                kind: "Limit".to_owned(),
                tif: "GTC".to_owned(),
                price: "95000.00".to_owned(),
                quantity: "0.001".to_owned(),
                status: "Untriggered".to_owned(),
                executed: "0".to_owned(),
                created_ms: now,
                updated_ms: now,
                stop_type: stop_type.to_owned(),
                market_unit: String::new(),
            });
            super::mapping::compound_id(MARKET, &id.to_string())
        })
    }

    pub fn posts_to_create(&self) -> usize {
        self.with_state(|s| {
            s.requests_seen
                .iter()
                .filter(|r| r.as_str() == "POST /v5/order/create")
                .count()
        })
    }
}

fn is_public(path: &str) -> bool {
    super::signer::is_public(path)
}

/// Bybit's envelope for a refusal: HTTP 200 and a code.
fn refusal(code: i64, msg: &str) -> Reply {
    Reply::json(
        200,
        json!({"retCode": code, "retMsg": msg, "result": {}, "retExtInfo": {},
            "time": SystemClock.now_ms()})
        .to_string(),
    )
}

fn success(result: &Value) -> Reply {
    Reply::json(
        200,
        json!({"retCode": 0, "retMsg": "OK", "result": result, "retExtInfo": {},
            "time": SystemClock.now_ms()})
        .to_string(),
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

fn params(request: &RecordedRequest) -> HashMap<String, String> {
    request
        .query()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode_component(k), decode_component(v)))
        .collect()
}

/// Checks the key, the timestamp window and the signature as Bybit does: the signature the HMAC of
/// `timestamp + key + window + (query | body)`.
fn authenticate(request: &RecordedRequest, state: &mut State) -> Option<Reply> {
    if request.header("x-bapi-api-key") != Some(API_KEY) {
        return Some(refusal(10003, "API key is invalid."));
    }
    let timestamp: i64 = request
        .header("x-bapi-timestamp")
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);
    let window: i64 = request
        .header("x-bapi-recv-window")
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);
    let server_now = SystemClock.now_ms() + state.clock_skew_ms;
    // Bybit accepts a time from `now - window` up to one second ahead of its own clock.
    if state.enforce_window && (timestamp < server_now - window || timestamp > server_now + 1000) {
        return Some(refusal(
            10002,
            "invalid request, please check your server timestamp or recv_window param",
        ));
    }
    let signed = if request.method.eq_ignore_ascii_case("GET") {
        request.query()
    } else {
        request.body.as_str()
    };
    let signer = BybitSigner::new(API_KEY, SECRET_KEY, Arc::new(SystemClock));
    if request.header("x-bapi-sign") != Some(signer.sign_request(timestamp, signed).as_str())
        || window != i64::try_from(RECV_WINDOW_MS).unwrap_or(0)
    {
        return Some(refusal(10004, "error sign!"));
    }
    state.timestamps_seen.push(timestamp);
    None
}

fn market_json() -> Value {
    json!({
        "symbol": MARKET, "baseCoin": "BTC", "quoteCoin": "USDT", "innovation": "0",
        "status": "Trading", "marginTrading": "utaOnly", "stTag": "0",
        "lotSizeFilter": {"basePrecision": "0.000001", "quotePrecision": "0.00000001",
            "minOrderQty": "0.000048", "maxOrderQty": "71.73956243", "minOrderAmt": "5",
            "maxOrderAmt": "4000000", "maxLimitOrderQty": "71.73956243",
            "maxMarketOrderQty": "71.73956243"},
        "priceFilter": {"tickSize": "0.01"},
        "riskParameters": {"priceLimitRatioX": "0.01", "priceLimitRatioY": "0.02"}
    })
}

fn key_info(state: &State) -> Value {
    json!({
        "id": "13770661", "note": "fake", "apiKey": API_KEY, "readOnly": i32::from(state.view_only_key),
        "secret": "", "permissions": {
            "ContractTrade": [], "Spot": if state.view_only_key { json!([]) } else { json!(["SpotTrade"]) },
            "Wallet": if state.can_withdraw { json!(["AccountTransfer", "Withdraw"]) } else { json!([]) },
            "Options": [], "Derivatives": [], "CopyTrading": [], "BlockTrade": [],
            "Exchange": [], "NFT": [], "Affiliate": []
        },
        "ips": ["203.0.113.7"], "type": 1, "deadlineDay": 90, "expiredAt": "2027-03-01T00:00:00Z",
        "createdAt": "2026-12-01T00:00:00Z", "unified": 0, "uta": i32::from(!state.classic),
        "userID": UID, "inviterID": 0, "vipLevel": "No VIP", "mktMakerLevel": "0",
        "affiliateID": 0, "rsaPublicKey": "", "isMaster": true, "parentUid": "0",
        "kycLevel": "LEVEL_DEFAULT", "kycRegion": ""
    })
}

fn wallet_json(state: &State, account_type: &str) -> Value {
    let held: Decimal = state
        .orders
        .iter()
        .filter(|o| o.is_open() && o.side == "Buy")
        .map(|o| {
            o.price.parse::<Decimal>().unwrap_or_default()
                * o.quantity.parse::<Decimal>().unwrap_or_default()
        })
        .sum();
    let mut usdt = json!({"coin": "USDT", "walletBalance": "10000", "locked": held.to_string(),
        "equity": "10000", "availableToWithdraw": "", "borrowAmount": "0.0"});
    let mut btc = json!({"coin": "BTC", "walletBalance": "0.6", "locked": "0.1",
        "equity": "0.6", "availableToWithdraw": "", "borrowAmount": "0.0"});
    if account_type == "SPOT" {
        usdt["free"] = json!((Decimal::from(10_000) - held).to_string());
        btc["free"] = json!("0.5");
    } else if state.reports_withdrawable {
        // What nothing uses: the balance less the orders' share, less a tenth of it in reserve.
        let reserve = |free: Decimal| (free * Decimal::new(9, 1)).round_dp(8).to_string();
        usdt["availableToWithdraw"] = json!(reserve(Decimal::from(10_000) - held));
        btc["availableToWithdraw"] = json!(reserve(Decimal::new(5, 1)));
    }
    let margin = if state.classic {
        ""
    } else if state.margin_in_use {
        "250.5"
    } else {
        "0"
    };
    json!({"list": [{"accountType": account_type, "totalInitialMargin": margin,
        "coin": [usdt, btc]}]})
}

/// A `nextPageCursor` shaped like Bybit's: order lists give `id%3Atime%2Cid%3Atime` (the percent
/// signs are part of the text, not an encoding of it) and some cursors carry `+`, `/` and `=`.
/// A client has to send the text back as it is, encoded once, and sign what it sent.
fn cursor_after(position: usize) -> String {
    format!("{position}%3A1672217748287%2C{position}%3A1672217748287+/=")
}

fn page_of(items: &[Value], query: &HashMap<String, String>, most: usize) -> Reply {
    let limit = query
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, most);
    // The cursor as Bybit reads it: the query is decoded once, which gives `position:time,...` (see
    // `cursor_after`). A cursor that was escaped twice is `position%3A...` here and is no cursor.
    let start: usize = match query.get("cursor").filter(|c| !c.is_empty()) {
        None => 0,
        Some(cursor) => match cursor.split(':').next().and_then(|c| c.parse().ok()) {
            Some(start) if cursor.contains(':') => start,
            _ => return refusal(10001, "Request parameter error: cursor is invalid."),
        },
    };
    let end = (start + limit).min(items.len());
    let next = if end < items.len() {
        cursor_after(end)
    } else {
        String::new()
    };
    success(
        &json!({"category": "spot", "list": items[start.min(end)..end], "nextPageCursor": next}),
    )
}

fn matches_filters(order: &FakeOrder, query: &HashMap<String, String>) -> bool {
    query.get("symbol").is_none_or(|s| s == &order.symbol)
        && query
            .get("orderId")
            .is_none_or(|n| n == &order.id.to_string())
        && query.get("orderLinkId").is_none_or(|n| n == &order.link_id)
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
    let is_write = method == "POST";
    if is_write && let Some(status) = state.status_for_next_write.take() {
        return Reply::json(status, "");
    }
    if method == "GET" && state.omit_lists.iter().any(|omitted| omitted == path) {
        return success(&json!({"category": "spot"}));
    }
    let body: Value = if is_write {
        serde_json::from_str(&request.body).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    match (method, path) {
        ("GET", "/v5/market/time") => {
            let now = SystemClock.now_ms() + state.clock_skew_ms;
            Reply::json(
                200,
                json!({"retCode": 0, "retMsg": "OK",
                    "result": {"timeSecond": (now / 1000).to_string(),
                        "timeNano": (now * 1_000_000).to_string()},
                    "retExtInfo": {}, "time": now})
                .to_string(),
            )
        }
        ("GET", "/v5/user/query-api") => success(&key_info(state)),
        ("GET", "/v5/account/wallet-balance") => {
            let wanted = if state.classic { "SPOT" } else { "UNIFIED" };
            match query.get("accountType").map(String::as_str) {
                Some(kind) if kind == wanted => success(&wallet_json(state, kind)),
                _ => refusal(10001, "accountType only support UNIFIED."),
            }
        }
        ("GET", "/v5/account/fee-rate") => {
            let symbol = query
                .get("symbol")
                .cloned()
                .unwrap_or_else(|| MARKET.to_owned());
            success(&json!({"list": [{"symbol": symbol, "takerFeeRate": "0.001",
                "makerFeeRate": "0.0008"}]}))
        }
        ("GET", "/v5/market/instruments-info") if state.live_market_data => Reply::json(
            200,
            match query.get("symbol").map(String::as_str) {
                None => include_str!("fixtures/instruments_first_three.json"),
                Some("BTCUSDT" | "btcusdt") => include_str!("fixtures/instruments_btcusdt.json"),
                Some(_) => include_str!("fixtures/instruments_unknown_symbol.json"),
            },
        ),
        ("GET", "/v5/market/tickers") if state.live_market_data => Reply::json(
            200,
            match query.get("symbol").map(String::as_str) {
                Some("BTCUSDT") => include_str!("fixtures/tickers_btcusdt.json"),
                Some("USDTBRL") => include_str!("fixtures/tickers_usdtbrl_no_book.json"),
                _ => include_str!("fixtures/error_tickers_unsupported_symbol.json"),
            },
        ),
        ("GET", "/v5/market/instruments-info") => {
            let list = match query.get("symbol") {
                Some(symbol) if symbol != MARKET => Vec::new(),
                _ => vec![market_json()],
            };
            success(&json!({"category": "spot", "list": list}))
        }
        // Bybit's tickers answer an unknown symbol with code 10001 (read live), where the list of
        // markets answers it with an empty list.
        ("GET", "/v5/market/tickers") if query.get("symbol").is_some_and(|s| s != MARKET) => {
            refusal(10001, "Not supported symbols")
        }
        ("GET", "/v5/market/tickers") => success(&json!({"category": "spot", "list": [{
            "symbol": MARKET, "bid1Price": "89999.50", "bid1Size": "1", "ask1Price": "90000.50",
            "ask1Size": "1", "lastPrice": "90000.00", "prevPrice24h": "89000", "volume24h": "100"
        }]})),
        ("POST", "/v5/order/create") => create(state, &body),
        ("POST", "/v5/order/cancel") => {
            let number = body["orderId"].as_str().and_then(|n| n.parse::<i64>().ok());
            let symbol = body["symbol"].as_str().unwrap_or_default().to_owned();
            let link = body["orderLinkId"].as_str().map(str::to_owned);
            // Bybit looks for an ordinary order unless the request names another kind.
            let wanted = body["orderFilter"].as_str().unwrap_or("Order").to_owned();
            let sink = state.push_sink.as_ref().map(|s| PushSink(Arc::clone(&s.0)));
            let cancelled = (!state.cancel_refused)
                .then(|| {
                    state.orders.iter_mut().find(|o| {
                        o.symbol == symbol
                            && o.is_open()
                            && o.cancel_filter() == wanted
                            && (number == Some(o.id) || link.as_deref() == Some(o.link_id.as_str()))
                    })
                })
                .flatten();
            match cancelled {
                Some(order) => {
                    order.status = "Cancelled".to_owned();
                    order.updated_ms = SystemClock.now_ms();
                    let reply = success(
                        &json!({"orderId": order.id.to_string(), "orderLinkId": order.link_id}),
                    );
                    if let Some(sink) = &sink {
                        sink.announce(order);
                    }
                    reply
                }
                None => refusal(170_213, "Order does not exist."),
            }
        }
        ("POST", "/v5/order/amend") => amend(state, &body),
        ("GET", "/v5/order/realtime") => {
            // `openOnly=1` lists the recently closed orders, not the open ones (the documentation
            // does not say whether it adds them; the adapter reads both lists either way).
            let closed = query.get("openOnly").is_some_and(|v| v == "1");
            let classic = state.classic;
            let mut items: Vec<&FakeOrder> = state
                .orders
                .iter()
                .filter(|o| {
                    matches_filters(o, &query)
                        && o.is_open() != closed
                        // A classic account's spot list holds ordinary orders by default.
                        && !(classic && !o.stop_type.is_empty())
                })
                .collect();
            items.sort_by_key(|o| std::cmp::Reverse(o.id));
            let items: Vec<Value> = items.into_iter().map(order_json).collect();
            page_of(&items, &query, 50)
        }
        ("GET", "/v5/order/history") => {
            let from: i64 = query
                .get("startTime")
                .and_then(|t| t.parse().ok())
                .unwrap_or(0);
            let to: i64 = query
                .get("endTime")
                .and_then(|t| t.parse().ok())
                .unwrap_or(i64::MAX);
            let status = query.get("orderStatus").cloned();
            let classic = state.classic;
            let mut items: Vec<&FakeOrder> = state
                .orders
                .iter()
                .filter(|o| {
                    matches_filters(o, &query)
                        && o.created_ms >= from
                        && o.created_ms <= to
                        && !o.is_open()
                        && match (&status, classic) {
                            // Classic spot has no `orderStatus` and keeps every closed order.
                            (_, true) => true,
                            (Some(status), false) => &o.status == status,
                            // A unified account's plain history leaves these out.
                            (None, false) => !o.hidden_from_history(),
                        }
                })
                .collect();
            items.sort_by_key(|o| std::cmp::Reverse(o.id));
            let items: Vec<Value> = items.into_iter().map(order_json).collect();
            page_of(&items, &query, 50)
        }
        ("GET", "/v5/execution/list") => {
            let mut items: Vec<&FakeTrade> = state
                .trades
                .iter()
                .filter(|t| {
                    query.get("symbol").is_none_or(|s| s == &t.symbol)
                        && query
                            .get("orderId")
                            .is_none_or(|n| n == &t.order_id.to_string())
                })
                .collect();
            items.sort_by_key(|t| std::cmp::Reverse(t.id));
            let items: Vec<Value> = items
                .into_iter()
                .map(|t| trade_json(t, &state.orders))
                .collect();
            page_of(&items, &query, 100)
        }
        _ => Reply::json(404, "{}"),
    }
}

/// Whether `value` is a multiple of `step`.
fn on_step(value: &str, step: &str) -> bool {
    let (Ok(value), Ok(step)) = (value.parse::<Decimal>(), step.parse::<Decimal>()) else {
        return false;
    };
    step > Decimal::ZERO && (value % step).is_zero()
}

fn create(state: &mut State, body: &Value) -> Reply {
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_owned();
    if state.view_only_key {
        return refusal(
            10005,
            "Permission denied, please check your API key permissions.",
        );
    }
    if state.refuse_create {
        state.refuse_create = false;
        return refusal(170_131, "Insufficient balance.");
    }
    if text("category") != "spot" {
        return refusal(10001, "params error: category");
    }
    let link = text("orderLinkId");
    if !link.is_empty()
        && state
            .orders
            .iter()
            .any(|o| o.link_id == link && o.is_open())
    {
        return refusal(170_141, "Duplicate clientOrderId");
    }
    let kind = text("orderType");
    if !matches!(kind.as_str(), "Limit" | "Market") {
        return refusal(170_116, "Invalid orderType.");
    }
    if kind == "Limit" && !on_step(&text("price"), "0.01") {
        return refusal(170_134, "The price has too many decimals.");
    }
    if kind == "Limit" && !on_step(&text("qty"), "0.000001") {
        return refusal(170_137, "Order quantity has too many decimals.");
    }
    if kind == "Market" && state.classic && body.get("marketUnit").is_some() {
        return refusal(10001, "marketUnit is not supported for classic accounts.");
    }
    // Bybit echoes the unit of a unified account's spot market order, and when the request names
    // none, applies its default: a buy is an amount of the quote coin, a sale of the base coin.
    let market_unit = if kind == "Market" && !state.classic {
        match body["marketUnit"].as_str() {
            Some(unit) if !unit.is_empty() => unit.to_owned(),
            _ if text("side") == "Sell" => "baseCoin".to_owned(),
            _ => "quoteCoin".to_owned(),
        }
    } else {
        String::new()
    };
    state.next_id += 1;
    let now = SystemClock.now_ms();
    let order = FakeOrder {
        id: state.next_id,
        symbol: text("symbol"),
        link_id: link,
        side: text("side"),
        kind,
        tif: if text("timeInForce").is_empty() {
            "IOC".to_owned()
        } else {
            text("timeInForce")
        },
        price: if text("price").is_empty() {
            "0".to_owned()
        } else {
            text("price")
        },
        quantity: text("qty"),
        status: "New".to_owned(),
        executed: "0".to_owned(),
        created_ms: now,
        updated_ms: now,
        stop_type: String::new(),
        market_unit,
    };
    let reply = json!({"orderId": order.id.to_string(), "orderLinkId": order.link_id});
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

fn amend(state: &mut State, body: &Value) -> Reply {
    let sink = state.push_sink.as_ref().map(|s| PushSink(Arc::clone(&s.0)));
    let number = body["orderId"].as_str().and_then(|n| n.parse::<i64>().ok());
    let symbol = body["symbol"].as_str().unwrap_or_default();
    let Some(order) = state
        .orders
        .iter_mut()
        .find(|o| number == Some(o.id) && o.symbol == symbol && o.is_open())
    else {
        return refusal(170_213, "Order does not exist.");
    };
    if let Some(quantity) = body["qty"].as_str() {
        let (new, done): (Decimal, Decimal) = (
            quantity.parse().unwrap_or_default(),
            order.executed.parse().unwrap_or_default(),
        );
        if new <= done {
            return refusal(
                170_313,
                "Order quantity must be greater than the executed quantity.",
            );
        }
        order.quantity = quantity.to_owned();
    }
    if let Some(price) = body["price"].as_str() {
        if !on_step(price, "0.01") {
            return refusal(170_134, "The price has too many decimals.");
        }
        order.price = price.to_owned();
    }
    order.updated_ms = SystemClock.now_ms();
    let reply = success(&json!({"orderId": order.id.to_string(), "orderLinkId": order.link_id}));
    if let Some(sink) = &sink {
        sink.announce(order);
    }
    reply
}

// ---- The account stream --------------------------------------------------------------------------

use std::collections::VecDeque;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

/// A fake of Bybit's private WebSocket: accepts connections, checks each `auth` request's key and
/// signature, answers `subscribe` and `ping`, and relays whatever a test pushes.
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

fn push_message(inner: &StreamInner, order: &Value) {
    let message = json!({"id": "fake", "topic": "order.spot",
        "creationTime": SystemClock.now_ms(), "data": [order]});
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

    /// Queues an order push for every open connection, as the server would wrap it.
    pub fn push(&self, order: &Value) {
        push_message(&self.inner, order);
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

    /// From now on, say nothing: no answer, no pongs.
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

fn auth_is_valid(request: &Value) -> bool {
    let args = &request["args"];
    let (Some(key), Some(expires), Some(signature)) =
        (args[0].as_str(), args[1].as_i64(), args[2].as_str())
    else {
        return false;
    };
    key == API_KEY
        && expires > SystemClock.now_ms()
        && BybitSigner::new(API_KEY, SECRET_KEY, Arc::new(SystemClock))
            .sign(&format!("GET/realtime{expires}"))
            == signature
}

fn serve_socket(stream: std::net::TcpStream, inner: &StreamInner) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(20)));
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    inner.connections.fetch_add(1, Ordering::SeqCst);
    let generation = inner.generation.load(Ordering::SeqCst);
    let mut authenticated = false;
    let mut subscribed = false;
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
                    let reply = match request["op"].as_str() {
                        Some("auth") => {
                            authenticated = auth_is_valid(&request);
                            Some(json!({"success": authenticated,
                                "ret_msg": if authenticated { "" } else { "Params Error" },
                                "op": "auth", "conn_id": "fake"}))
                        }
                        Some("subscribe") => {
                            subscribed = authenticated;
                            Some(json!({"success": authenticated,
                                "ret_msg": if authenticated { "" } else { "Request not authorized" },
                                "op": "subscribe", "conn_id": "fake"}))
                        }
                        Some("ping") => Some(json!({"success": true, "ret_msg": "pong",
                            "conn_id": "fake", "op": "ping"})),
                        _ => None,
                    };
                    // A private connection answers a ping with `op: pong` and the time.
                    let reply = reply.map(|mut value| {
                        if value["op"] == "ping" {
                            value = json!({"req_id": request["req_id"], "op": "pong",
                                "args": [SystemClock.now_ms().to_string()], "conn_id": "fake"});
                        }
                        value
                    });
                    if let Some(reply) = reply
                        && socket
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

/// One order push in the shape of the published `order` topic.
pub fn order_push(symbol: &str, order_id: i64, link_id: &str, status: &str, filled: &str) -> Value {
    let executed: Decimal = filled.parse().unwrap_or_default();
    let price: Decimal = PRICE.parse().unwrap_or_default();
    let now = SystemClock.now_ms().to_string();
    json!({
        "category": "spot", "symbol": symbol, "orderId": order_id.to_string(),
        "orderLinkId": link_id, "side": "Buy", "orderType": "Limit", "timeInForce": "GTC",
        "price": PRICE, "qty": "0.001", "orderStatus": status, "cancelType": "UNKNOWN",
        "rejectReason": "EC_NoError", "avgPrice": if executed > Decimal::ZERO { PRICE } else { "" },
        "leavesQty": "0", "leavesValue": "0", "cumExecQty": filled,
        "cumExecValue": (executed * price).to_string(), "cumExecFee": "0",
        "stopOrderType": "", "triggerPrice": "0.00", "marketUnit": "",
        "createdTime": now, "updatedTime": now
    })
}

/// The fake REST API and stream together, as the conformance suite drives them.
pub struct BybitExchange {
    pub rest: FakeBybit,
    pub stream: FakeStream,
}

impl BybitExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeBybit::start(),
            stream: FakeStream::start(),
        }
    }

    /// From now on the REST fake announces every order it creates, amends or cancels on the stream,
    /// as Bybit does (an order push for each change, whatever caused it). Off by default: the
    /// conformance suite announces by hand, to test the stream's own cases.
    pub fn announce_rest_changes(&self) {
        let sink = self.stream.sink();
        self.rest.with_state(|s| s.push_sink = Some(sink));
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let (symbol, number) = super::mapping::split_id(id).expect("a compound order id");
        let number: i64 = number.parse().expect("a numeric order id");
        let link = self.rest.with_state(|s| {
            s.orders
                .iter()
                .find(|o| o.id == number)
                .map(|o| o.link_id.clone())
                .unwrap_or_default()
        });
        self.stream.push(&order_push(
            symbol,
            number,
            &link,
            bybit_status(status, filled),
            filled,
        ));
    }
}

impl crate::testing::conformance::Exchange for BybitExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Bybit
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
        // The order is already filled in the fake, so Bybit's "order does not exist" is what it says.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_market_order_without_a_unit_gets_bybits_default_and_the_lists_echo_it() {
        let mut state = State::default();
        for (side, unit) in [("Buy", "quoteCoin"), ("Sell", "baseCoin")] {
            let body = json!({"category": "spot", "symbol": MARKET, "side": side,
                "orderType": "Market", "qty": "0.001", "orderLinkId": format!("d-{side}")});
            create(&mut state, &body);
            let order = state.orders.last().expect("an order");
            assert_eq!(order.market_unit, unit);
            assert_eq!(order_json(order)["marketUnit"], unit);
        }
        // Named, the unit is kept; a limit order and a classic account's order have none.
        let body = json!({"category": "spot", "symbol": MARKET, "side": "Buy",
            "orderType": "Market", "qty": "0.001", "marketUnit": "baseCoin"});
        create(&mut state, &body);
        assert_eq!(state.orders.last().unwrap().market_unit, "baseCoin");
        let body = json!({"category": "spot", "symbol": MARKET, "side": "Buy",
            "orderType": "Limit", "qty": "0.001", "price": "90000.00"});
        create(&mut state, &body);
        assert_eq!(state.orders.last().unwrap().market_unit, "");
        state.classic = true;
        let body = json!({"category": "spot", "symbol": MARKET, "side": "Buy",
            "orderType": "Market", "qty": "50"});
        create(&mut state, &body);
        assert_eq!(state.orders.last().unwrap().market_unit, "");
    }
}
