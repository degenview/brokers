//! A stateful stand-in for Kraken's spot REST API and its authenticated WebSocket v2 `executions`
//! channel, for tests. It keeps orders and trades, checks the key, the signature and the nonce of
//! every private request the way Kraken documents, honours the requests this crate makes and
//! replies in the shapes of the published specification. Behaviour switches let a test model the
//! failures that matter: an order accepted whose reply is lost, a refusal, a rate limit, a revoked
//! key, a key without a permission.
//!
//! The shapes are **constructed from the documentation, not captured from the live service.** What
//! it cannot tell us is listed in `docs/kraken.md` (for one, the text Kraken gives for a reused
//! client order id is invented here).

use std::collections::{HashMap, VecDeque};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signer::KrakenSigner;
use super::{FIELD_API_KEY, FIELD_PRIVATE_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "fake-kraken-api-key-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ+";
/// A valid base64 string, as Kraken's private keys are.
pub const PRIVATE_KEY: &str =
    "ZmFrZS1rcmFrZW4tcHJpdmF0ZS1rZXktbWF0ZXJpYWwtZm9yLXRlc3RzLTAxMjM0NTY3ODktQUJDREVGR0hJSg==";
/// The account every fake belongs to.
pub const IBAN: &str = "AA11 BBBB 2222 CCCC";
const MARKET: &str = "BTC/USD";
const ALTNAME: &str = "XBTUSD";
const KEY_NAME: &str = "XXBTZUSD";
const PRICE: &str = "90000.0";
const ALL_PERMISSIONS: [&str; 6] = [
    "query-funds",
    "query-open-trades",
    "query-closed-trades",
    "modify-trades",
    "close-trades",
    "create-ws-token",
];

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_PRIVATE_KEY, PRIVATE_KEY)
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap_or_default()
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub txid: String,
    pub cl_ord_id: String,
    pub side: String,
    pub kind: String,
    pub price: String,
    pub price2: String,
    pub oflags: String,
    pub tif: String,
    pub vol: String,
    /// `pending`, `open`, `closed`, `canceled` or `expired`.
    pub status: String,
    pub vol_exec: String,
    pub opened_ms: i64,
    pub closed_ms: Option<i64>,
}

impl FakeOrder {
    /// An open good-til-cancelled limit buy, as the fake would have made it.
    pub fn limit(txid: &str, cl_ord_id: &str, vol: &str, price: &str) -> Self {
        Self {
            txid: txid.to_owned(),
            cl_ord_id: cl_ord_id.to_owned(),
            side: "buy".to_owned(),
            kind: "limit".to_owned(),
            price: price.to_owned(),
            price2: String::new(),
            oflags: "fciq".to_owned(),
            tif: "gtc".to_owned(),
            vol: vol.to_owned(),
            status: "open".to_owned(),
            vol_exec: "0".to_owned(),
            opened_ms: SystemClock.now_ms(),
            closed_ms: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FakeTrade {
    pub txid: String,
    pub ordertxid: String,
    pub side: String,
    pub price: String,
    pub vol: String,
    pub time_ms: i64,
}

/// A refusal Kraken is made to give for the next private request.
#[derive(Clone, Debug)]
pub enum Fault {
    /// `{"error": ["<text>"]}` with HTTP 200, as Kraken usually answers.
    Error(String),
    /// A bare HTTP status with no body Kraken would send.
    Status(u16),
}

pub struct State {
    pub orders: Vec<FakeOrder>,
    pub trades: Vec<FakeTrade>,
    next_id: u64,
    pub last_nonce: u64,
    /// Every nonce a private request carried, in the order they arrived.
    pub nonces_seen: Vec<u64>,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the funds would be.
    pub refuse_create: bool,
    /// Answer the next N private requests as the rate limit does.
    pub rate_limit_next: usize,
    /// Answer every private request as a deleted key would be.
    pub revoked: bool,
    /// What the key may do, in Kraken's words.
    pub permissions: Vec<String>,
    /// Create the next order, then answer it with this instead of the success.
    pub fault_after_create: Option<Fault>,
    /// Answer the next order write with this, doing nothing.
    pub fault_for_next_write: Option<Fault>,
    /// Refuse every cancel as "unknown order", whatever the order is.
    pub cancel_refused: bool,
    /// How far Kraken's clock is ahead of this computer's.
    pub clock_skew_ms: i64,
    /// Every request, as `METHOD path`; a dry run of an order is `POST /0/private/AddOrder?validate`.
    pub requests_seen: Vec<String>,
    /// Real (not validated) `AddOrder` requests received, whatever they came to.
    pub order_posts: usize,
    pub amends: Vec<HashMap<String, String>>,
    /// Tokens `GetWebSocketsToken` handed out.
    pub tokens: Vec<String>,
    /// Push `pending_new` and `new` events to the stream when an order is created.
    pub announce_creates: bool,
    /// The fee asset trades report (`USD`, or the base asset `XBT`).
    pub fee_asset: String,
    /// The text of the last form body received, signature checks included.
    pub last_body: String,
}

impl Default for State {
    fn default() -> Self {
        Self {
            orders: Vec::new(),
            trades: Vec::new(),
            next_id: 0,
            last_nonce: 0,
            nonces_seen: Vec::new(),
            drop_reply_after_create: false,
            refuse_create: false,
            rate_limit_next: 0,
            revoked: false,
            permissions: ALL_PERMISSIONS.iter().map(|p| (*p).to_owned()).collect(),
            fault_after_create: None,
            fault_for_next_write: None,
            cancel_refused: false,
            clock_skew_ms: 0,
            requests_seen: Vec::new(),
            order_posts: 0,
            amends: Vec::new(),
            tokens: Vec::new(),
            announce_creates: false,
            fee_asset: "USD".to_owned(),
            last_body: String::new(),
        }
    }
}

type Outbox = Arc<Mutex<VecDeque<String>>>;

pub struct FakeKraken {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn answer(result: &Value) -> Reply {
    Reply::json(200, json!({"error": [], "result": result}).to_string())
}

fn refusal(text: &str) -> Reply {
    Reply::json(200, json!({"error": [text]}).to_string())
}

fn fault_reply(fault: &Fault) -> Reply {
    match fault {
        Fault::Error(text) => refusal(text),
        Fault::Status(status) => Reply::json(*status, "{}"),
    }
}

fn seconds(ms: i64) -> Value {
    serde_json::Number::from_f64(ms as f64 / 1000.0).map_or(Value::Null, Value::Number)
}

fn order_open(order: &FakeOrder) -> bool {
    matches!(order.status.as_str(), "pending" | "open")
}

fn trades_of<'a>(state: &'a State, txid: &str) -> Vec<&'a FakeTrade> {
    state
        .trades
        .iter()
        .filter(|t| t.ordertxid == txid)
        .collect()
}

fn order_json(order: &FakeOrder, state: &State, with_trades: bool) -> Value {
    let executed = d(&order.vol_exec);
    let cost = executed * d(PRICE);
    let fee = cost * d("0.0026");
    let mut value = json!({
        "refid": null, "userref": 0, "cl_ord_id": order.cl_ord_id, "status": order.status,
        "opentm": seconds(order.opened_ms), "starttm": 0, "expiretm": 0,
        "descr": {
            "pair": ALTNAME, "type": order.side, "ordertype": order.kind,
            "price": order.price, "price2": order.price2, "leverage": "none",
            "order": format!("{} {} {ALTNAME} @ {} {}", order.side, order.vol, order.kind, order.price),
            "close": ""
        },
        "vol": order.vol, "vol_exec": order.vol_exec, "cost": cost.to_string(),
        "fee": fee.to_string(),
        "price": if executed > Decimal::ZERO { PRICE } else { "0.00000" },
        "stopprice": "0.00000", "limitprice": "0.00000", "misc": "", "oflags": order.oflags,
        "time_in_force": order.tif,
    });
    if let Some(closed) = order.closed_ms {
        value["closetm"] = seconds(closed);
        value["reason"] = Value::Null;
    }
    if with_trades {
        value["trades"] = trades_of(state, &order.txid)
            .iter()
            .map(|t| json!(t.txid))
            .collect();
    }
    value
}

fn trade_json(trade: &FakeTrade) -> Value {
    let cost = d(&trade.vol) * d(&trade.price);
    json!({
        "ordertxid": trade.ordertxid, "postxid": "TKH2SE-M7IF5-CFI7LT", "pair": ALTNAME,
        "time": seconds(trade.time_ms), "type": trade.side, "ordertype": "limit",
        "price": trade.price, "cost": cost.to_string(), "fee": (cost * d("0.0026")).to_string(),
        "vol": trade.vol, "margin": "0.0000", "misc": "", "maker": true
    })
}

/// What a conformance scenario calls a status, in Kraken's words.
fn kraken_status(status: &str) -> &'static str {
    match status {
        "FILLED" => "closed",
        "CANCELLED" | "CANCELED" => "canceled",
        _ => "open",
    }
}

fn pair_json(altname: &str, ws: &str, base: &str, quote: &str, class: &str, tick: &str) -> Value {
    json!({
        "altname": altname, "wsname": ws, "aclass_base": class, "base": base,
        "aclass_quote": "currency", "quote": quote, "lot": "unit", "cost_decimals": 5,
        "pair_decimals": if tick == "0.1" { 1 } else { 2 }, "lot_decimals": 8, "lot_multiplier": 1,
        "leverage_buy": [], "leverage_sell": [], "fees": [], "fees_maker": [],
        "fee_volume_currency": "ZUSD", "margin_call": 80, "margin_stop": 40,
        "ordermin": "0.00005", "costmin": "0.5", "tick_size": tick, "status": "online",
        "long_position_limit": 1, "short_position_limit": 1
    })
}

pub fn pairs_json() -> Value {
    json!({
        KEY_NAME: pair_json(ALTNAME, "XBT/USD", "XXBT", "ZUSD", "currency", "0.1"),
        "XETHZEUR": pair_json("ETHEUR", "ETH/EUR", "XETH", "ZEUR", "currency", "0.01"),
        // A tokenized stock: not a market this adapter offers.
        "AAPLxUSD": pair_json("AAPLxUSD", "AAPLx/USD", "AAPLx", "ZUSD", "tokenized_asset", "0.01"),
    })
}

impl FakeKraken {
    fn start(outbox: Outbox) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            route(&mut state, request, &outbox)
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
                .position(|o| o.txid == id)
                .expect("a known order");
            let before = d(&state.orders[index].vol_exec);
            let after = d(filled);
            let now = SystemClock.now_ms();
            let order = &mut state.orders[index];
            order.status = kraken_status(status).to_owned();
            order.vol_exec = filled.to_owned();
            if order.status != "open" {
                order.closed_ms = Some(now);
            }
            if after > before {
                let number = state.trades.len() + 1;
                state.trades.push(FakeTrade {
                    txid: format!("TFAKE{number:02}-AAAAA-BBBBBB"),
                    ordertxid: id.to_owned(),
                    side: "buy".to_owned(),
                    price: PRICE.to_owned(),
                    vol: (after - before).to_string(),
                    time_ms: now + i64::try_from(number).unwrap_or(0),
                });
            }
        });
    }

    pub fn posts_to_create(&self) -> usize {
        self.with_state(|s| s.order_posts)
    }
}

fn decode_component(text: &str) -> String {
    let text = text.replace('+', " ");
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

fn parse_pairs(text: &str) -> HashMap<String, String> {
    text.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode_component(k), decode_component(v)))
        .collect()
}

/// Checks the key, the signature and the nonce as Kraken documents them.
fn authenticate(request: &RecordedRequest, state: &mut State) -> Option<Reply> {
    if request.header("api-key") != Some(API_KEY) {
        return Some(refusal("EAPI:Invalid key"));
    }
    if request.header("content-type") != Some("application/x-www-form-urlencoded") {
        return Some(refusal("EGeneral:Invalid arguments"));
    }
    let fields = parse_pairs(&request.body);
    let Some(nonce) = fields.get("nonce").and_then(|n| n.parse::<u64>().ok()) else {
        return Some(refusal("EAPI:Invalid nonce"));
    };
    let signer = KrakenSigner::new(API_KEY, PRIVATE_KEY, Arc::new(SystemClock)).expect("a key");
    let expected = signer.sign(request.path(), nonce, &request.body);
    if request.header("api-sign") != Some(expected.as_str()) {
        return Some(refusal("EAPI:Invalid signature"));
    }
    if nonce <= state.last_nonce {
        return Some(refusal("EAPI:Invalid nonce"));
    }
    state.last_nonce = nonce;
    state.nonces_seen.push(nonce);
    None
}

fn next_txid(state: &mut State) -> String {
    state.next_id += 1;
    format!("OFAKE{:02}-AAAAA-BBBBBB", state.next_id)
}

fn is_private(path: &str) -> bool {
    path.starts_with("/0/private/")
}

fn route(state: &mut State, request: &RecordedRequest, outbox: &Outbox) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    let fields = if method == "POST" {
        parse_pairs(&request.body)
    } else {
        parse_pairs(request.query())
    };
    let dry_run = fields.get("validate").is_some_and(|v| v == "true");
    state.requests_seen.push(if dry_run {
        format!("{method} {path}?validate")
    } else {
        format!("{method} {path}")
    });
    if path == "/0/private/AddOrder" && !dry_run {
        state.order_posts += 1;
    }
    if is_private(path) {
        state.last_body = request.body.clone();
        if state.revoked {
            return refusal("EAPI:Invalid key");
        }
        if let Some(refused) = authenticate(request, state) {
            return refused;
        }
        if state.rate_limit_next > 0 {
            state.rate_limit_next -= 1;
            return refusal("EAPI:Rate limit exceeded");
        }
        if !dry_run
            && matches!(
                path,
                "/0/private/AddOrder" | "/0/private/CancelOrder" | "/0/private/AmendOrder"
            )
            && let Some(fault) = state.fault_for_next_write.take()
        {
            return fault_reply(&fault);
        }
    }
    let get = |key: &str| fields.get(key).cloned().unwrap_or_default();
    let permitted = |state: &State, name: &str| state.permissions.iter().any(|p| p == name);
    match (method, path) {
        ("GET", "/0/public/Time") => {
            let now = SystemClock.now_ms() + state.clock_skew_ms;
            answer(
                &json!({"unixtime": now.div_euclid(1000), "rfc1123": "Sun, 13 Dec 26 12:00:00 +0000"}),
            )
        }
        ("GET", "/0/public/AssetPairs") => match fields.get("pair") {
            Some(pair) if ![ALTNAME, KEY_NAME, "XBT/USD"].contains(&pair.as_str()) => {
                if pair == "ETHEUR" {
                    answer(&json!({"XETHZEUR": pairs_json()["XETHZEUR"].clone()}))
                } else {
                    refusal("EQuery:Unknown asset pair")
                }
            }
            Some(_) => answer(&json!({KEY_NAME: pairs_json()[KEY_NAME].clone()})),
            None => answer(&pairs_json()),
        },
        ("GET", "/0/public/Ticker") => {
            let pair = get("pair");
            if ![ALTNAME, KEY_NAME].contains(&pair.as_str()) {
                return refusal("EQuery:Unknown asset pair");
            }
            answer(&json!({KEY_NAME: {
                "a": ["90000.5", "1", "1.000"], "b": ["89999.5", "1", "1.000"],
                "c": [PRICE, "0.10000000"], "v": ["1", "2"], "p": [PRICE, PRICE],
                "t": [1, 2], "l": [PRICE, PRICE], "h": [PRICE, PRICE], "o": PRICE
            }}))
        }
        ("POST", "/0/private/GetApiKeyInfo") => answer(&json!({
            "key_name": "fake", "permissions": state.permissions, "iban": IBAN,
            "nonce": state.last_nonce, "ip_allowlist": [], "valid_until": 0, "signing_alg": "hmac-sha512"
        })),
        ("POST", "/0/private/BalanceEx") => answer(&json!({
            "ZUSD": {"balance": "10000.0000", "hold_trade": "0.0000"},
            "XXBT": {"balance": "0.6000000000", "hold_trade": "0.1000000000"},
            "XBT.F": {"balance": "1.0000000000", "hold_trade": "0.0000000000"},
            "ETH2.S": {"balance": "2.0000000000", "hold_trade": "0.0000000000"}
        })),
        ("POST", "/0/private/TradeVolume") => answer(&json!({
            "currency": "ZUSD", "volume": "1000.0000",
            "fees": {KEY_NAME: {"fee": "0.4000", "minfee": "0.1000", "maxfee": "0.4000"}},
            "fees_maker": {KEY_NAME: {"fee": "0.2500", "minfee": "0.0000", "maxfee": "0.2500"}}
        })),
        ("POST", "/0/private/GetWebSocketsToken") => {
            if !permitted(state, "create-ws-token") {
                return refusal("EGeneral:Permission denied");
            }
            let token = format!(
                "fake-ws-token-{}-{}",
                state.tokens.len() + 1,
                SystemClock.now_ms()
            );
            state.tokens.push(token.clone());
            answer(&json!({"token": token, "expires": 900}))
        }
        ("POST", "/0/private/AddOrder") => add_order(state, &fields, dry_run, outbox),
        ("POST", "/0/private/AmendOrder") => {
            if !permitted(state, "modify-trades") && !permitted(state, "close-trades") {
                return refusal("EGeneral:Permission denied");
            }
            state.amends.push(fields.clone());
            let Some(order) = state
                .orders
                .iter_mut()
                .find(|o| o.txid == get("txid") && order_open(o))
            else {
                return refusal("EOrder:Unknown order");
            };
            if let Some(price) = fields.get("limit_price") {
                if (d(price) * Decimal::TEN).fract() != Decimal::ZERO {
                    return refusal("EOrder:Invalid price");
                }
                order.price.clone_from(price);
            }
            if let Some(qty) = fields.get("order_qty") {
                order.vol.clone_from(qty);
            }
            answer(&json!({"amend_id": "AFAKE0-AAAAA-BBBBBB"}))
        }
        ("POST", "/0/private/CancelOrder") => {
            let cancelled = (!state.cancel_refused)
                .then(|| {
                    state
                        .orders
                        .iter_mut()
                        .find(|o| o.txid == get("txid") && order_open(o))
                })
                .flatten();
            match cancelled {
                Some(order) => {
                    order.status = "canceled".to_owned();
                    order.closed_ms = Some(SystemClock.now_ms());
                    answer(&json!({"count": 1}))
                }
                None => refusal("EOrder:Unknown order"),
            }
        }
        ("POST", "/0/private/OpenOrders") => {
            let wanted = fields.get("cl_ord_id");
            let open: serde_json::Map<String, Value> = state
                .orders
                .iter()
                .filter(|o| order_open(o) && wanted.is_none_or(|w| w == &o.cl_ord_id))
                .map(|o| (o.txid.clone(), order_json(o, state, false)))
                .collect();
            answer(&json!({"open": open}))
        }
        ("POST", "/0/private/ClosedOrders") => {
            let wanted = fields.get("cl_ord_id");
            let closed: serde_json::Map<String, Value> = state
                .orders
                .iter()
                .filter(|o| !order_open(o) && wanted.is_none_or(|w| w == &o.cl_ord_id))
                .map(|o| (o.txid.clone(), order_json(o, state, false)))
                .collect();
            answer(&json!({"closed": closed, "count": closed.len()}))
        }
        ("POST", "/0/private/QueryOrders") => {
            let with_trades = fields.get("trades").is_some_and(|v| v == "true");
            let mut found = serde_json::Map::new();
            for txid in get("txid").split(',') {
                match state.orders.iter().find(|o| o.txid == txid) {
                    Some(order) => {
                        found.insert(txid.to_owned(), order_json(order, state, with_trades));
                    }
                    None => return refusal("EOrder:Unknown order"),
                }
            }
            answer(&Value::Object(found))
        }
        ("POST", "/0/private/TradesHistory") => {
            let trades: serde_json::Map<String, Value> = state
                .trades
                .iter()
                .map(|t| (t.txid.clone(), trade_json(t)))
                .collect();
            answer(&json!({"trades": trades, "count": trades.len()}))
        }
        ("POST", "/0/private/QueryTrades") => {
            let mut found = serde_json::Map::new();
            for txid in get("txid").split(',') {
                match state.trades.iter().find(|t| t.txid == txid) {
                    Some(trade) => {
                        found.insert(txid.to_owned(), trade_json(trade));
                    }
                    None => return refusal("EQuery:Invalid trade id"),
                }
            }
            answer(&Value::Object(found))
        }
        _ => Reply::json(404, "{}"),
    }
}

fn add_order(
    state: &mut State,
    fields: &HashMap<String, String>,
    dry_run: bool,
    outbox: &Outbox,
) -> Reply {
    let get = |key: &str, default: &str| {
        fields
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_owned())
    };
    if !state.permissions.iter().any(|p| p == "modify-trades") {
        return refusal("EGeneral:Permission denied");
    }
    let pair = get("pair", "");
    if ![ALTNAME, KEY_NAME].contains(&pair.as_str()) {
        return refusal("EQuery:Unknown asset pair");
    }
    let volume = d(&get("volume", "0"));
    if volume < d("0.00005") {
        return refusal("EOrder:Order minimum not met");
    }
    let price = get("price", "");
    if !price.is_empty() && (d(&price) * Decimal::TEN).fract() != Decimal::ZERO {
        return refusal("EOrder:Invalid price");
    }
    if state.refuse_create || volume == d("99999") {
        state.refuse_create = false;
        return refusal("EOrder:Insufficient funds");
    }
    let client_id = get("cl_ord_id", "");
    if dry_run {
        return answer(
            &json!({"descr": {"order": format!("{} {} {pair} @ {}", get("type", ""), volume, get("ordertype", ""))}}),
        );
    }
    if state
        .orders
        .iter()
        .any(|o| !client_id.is_empty() && o.cl_ord_id == client_id && order_open(o))
    {
        // Kraken's real answer to a reused id is not documented; this text is made up.
        return refusal("EGeneral:Invalid arguments:cl_ord_id");
    }
    let txid = next_txid(state);
    let order = FakeOrder {
        txid: txid.clone(),
        cl_ord_id: client_id,
        side: get("type", "buy"),
        kind: get("ordertype", "limit"),
        price,
        price2: get("price2", ""),
        oflags: get("oflags", "fciq"),
        tif: get("timeinforce", "GTC").to_lowercase(),
        vol: volume.to_string(),
        status: "open".to_owned(),
        vol_exec: "0".to_owned(),
        opened_ms: SystemClock.now_ms(),
        closed_ms: None,
    };
    if state.announce_creates {
        let items = [
            create_event(&order, "pending_new", "pending_new"),
            json!({"timestamp": now_rfc3339(), "order_status": "new", "exec_type": "new",
                "order_userref": 0, "order_id": txid}),
        ];
        let message =
            json!({"channel": "executions", "type": "update", "data": items, "sequence": 1});
        outbox
            .lock()
            .expect("outbox")
            .push_back(message.to_string());
    }
    state.orders.push(order);
    let reply = answer(&json!({
        "descr": {"order": format!("{} {} {ALTNAME} @ {}", get("type", ""), volume, get("ordertype", ""))},
        "txid": [txid]
    }));
    if let Some(fault) = state.fault_after_create.take() {
        fault_reply(&fault)
    } else if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        Reply::Drop
    } else {
        reply
    }
}

// ---- The account stream --------------------------------------------------------------------------

fn now_rfc3339() -> String {
    // Kraken's timestamps are UTC with microseconds; a fixed shape with the current second is
    // enough for the adapter, which only reads it.
    let ms = SystemClock.now_ms();
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since the epoch.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}000Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        ms.rem_euclid(1000)
    )
}

/// A JSON number with the digits of `text`, as Kraken's stream sends amounts.
fn number(text: &str) -> Value {
    serde_json::Number::from_f64(text.parse::<f64>().unwrap_or(0.0))
        .map_or(Value::Null, Value::Number)
}

/// The full description of an order, as a snapshot (and a `pending_new` event) carries it.
pub fn create_event(order: &FakeOrder, status: &str, exec_type: &str) -> Value {
    json!({
        "order_id": order.txid, "cl_ord_id": order.cl_ord_id, "symbol": MARKET,
        "side": order.side, "order_type": order.kind, "order_qty": number(&order.vol),
        "limit_price": number(&order.price), "time_in_force": order.tif,
        "post_only": order.oflags.contains("post"), "cum_qty": number(&order.vol_exec),
        "cum_cost": number("0"), "avg_price": number("0"), "order_status": status,
        "exec_type": exec_type, "order_userref": 0, "timestamp": now_rfc3339()
    })
}

/// A fake of Kraken's authenticated WebSocket: accepts connections, checks each `subscribe`
/// request's token, answers it, sends a snapshot of the open orders, then relays whatever a test
/// pushes with a heartbeat in between, as the real server does.
pub struct FakeStream {
    pub url: String,
    inner: Arc<StreamInner>,
    thread: Option<JoinHandle<()>>,
    address: String,
}

struct StreamInner {
    stop: AtomicBool,
    /// Bumped to make every connection close.
    generation: AtomicU64,
    connections: AtomicU64,
    requests: Mutex<Vec<Value>>,
    outbox: Outbox,
    state: Arc<Mutex<State>>,
    /// Send nothing at all (a dead feed).
    silent: AtomicBool,
    /// Refuse every subscription.
    refuse: AtomicBool,
    /// Heartbeats are sent.
    heartbeats: AtomicBool,
}

impl FakeStream {
    fn start(state: Arc<Mutex<State>>, outbox: Outbox) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("address").to_string();
        let inner = Arc::new(StreamInner {
            stop: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
            outbox,
            state,
            silent: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
            heartbeats: AtomicBool::new(true),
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

    /// Queues `items` as one `executions` update for the next connection that is listening.
    pub fn push_update(&self, items: &[Value]) {
        let message =
            json!({"channel": "executions", "type": "update", "data": items, "sequence": 7});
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

    /// From now on, say nothing: no answer, no heartbeat.
    pub fn go_silent(&self, silent: bool) {
        self.inner.silent.store(silent, Ordering::SeqCst);
    }

    /// Answer every subscription with a refusal.
    pub fn refuse_subscriptions(&self, refuse: bool) {
        self.inner.refuse.store(refuse, Ordering::SeqCst);
    }

    /// Stop sending heartbeats but keep answering.
    pub fn stop_heartbeats(&self) {
        self.inner.heartbeats.store(false, Ordering::SeqCst);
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
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(20)));
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    inner.connections.fetch_add(1, Ordering::SeqCst);
    let generation = inner.generation.load(Ordering::SeqCst);
    let mut subscribed = false;
    let mut last_beat = std::time::Instant::now();
    // The status message Kraken sends on connecting.
    let _ = socket.send(tungstenite::Message::text(
        json!({"channel": "status", "type": "update", "data": [{"api_version": "v2",
            "connection_id": 1, "system": "online", "version": "2.0.0"}]})
        .to_string(),
    ));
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
                // What the client sent is kept as the server received it, numbers and all.
                if let Ok(request) = serde_json::from_str::<Value>(text.as_str()) {
                    inner
                        .requests
                        .lock()
                        .expect("requests")
                        .push(request.clone());
                    if inner.silent.load(Ordering::SeqCst) {
                        continue;
                    }
                    if request["method"] == "ping" {
                        // As the real server does, on this socket too.
                        let _ = socket.send(tungstenite::Message::text(
                            json!({"method": "pong", "req_id": request["req_id"],
                                "time_in": now_rfc3339(), "time_out": now_rfc3339()})
                            .to_string(),
                        ));
                    }
                    if request["method"] == "subscribe" {
                        let token = request["params"]["token"].as_str().unwrap_or_default();
                        let known = inner
                            .state
                            .lock()
                            .expect("fake state")
                            .tokens
                            .iter()
                            .any(|t| t == token);
                        let valid = known
                            && request["params"]["channel"] == "executions"
                            && !inner.refuse.load(Ordering::SeqCst);
                        let reply = if valid {
                            subscribed = true;
                            json!({"method": "subscribe", "req_id": request["req_id"],
                                "result": {"channel": "executions", "maxratecount": 150,
                                    "snap_orders": true, "snap_trades": false, "warnings": []},
                                "success": true, "time_in": now_rfc3339(), "time_out": now_rfc3339()})
                        } else {
                            json!({"method": "subscribe", "req_id": request["req_id"],
                                "error": "EGeneral:Invalid arguments:token", "success": false,
                                "time_in": now_rfc3339(), "time_out": now_rfc3339()})
                        };
                        let _ = socket.send(tungstenite::Message::text(reply.to_string()));
                        if valid {
                            let items: Vec<Value> = {
                                let state = inner.state.lock().expect("fake state");
                                state
                                    .orders
                                    .iter()
                                    .filter(|o| order_open(o))
                                    .map(|o| {
                                        let status = if d(&o.vol_exec) > Decimal::ZERO {
                                            "partially_filled"
                                        } else {
                                            "new"
                                        };
                                        let mut item = create_event(o, status, "status");
                                        item["cum_qty"] = number(&o.vol_exec);
                                        item
                                    })
                                    .collect()
                            };
                            let snapshot = json!({"channel": "executions", "type": "snapshot",
                                "data": items, "sequence": 1});
                            let _ = socket.send(tungstenite::Message::text(snapshot.to_string()));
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
        let live = subscribed && !inner.silent.load(Ordering::SeqCst);
        if live
            && inner.heartbeats.load(Ordering::SeqCst)
            && last_beat.elapsed() >= std::time::Duration::from_millis(100)
        {
            // The real server sends one a second; a test does not wait that long.
            last_beat = std::time::Instant::now();
            if socket
                .send(tungstenite::Message::text(r#"{"channel":"heartbeat"}"#))
                .is_err()
            {
                return;
            }
        }
        if live {
            let next = inner.outbox.lock().expect("outbox").pop_front();
            if let Some(text) = next
                && socket.send(tungstenite::Message::text(text)).is_err()
            {
                return;
            }
        }
    }
}

// ---- Events as Kraken sends them ---------------------------------------------------------------

/// A `new` event: Kraken sends nothing in it but the status.
pub fn new_event(order_id: &str) -> Value {
    json!({"timestamp": now_rfc3339(), "order_status": "new", "exec_type": "new",
        "order_userref": 0, "order_id": order_id})
}

/// A `trade` event: the quantities of one fill and the order's running totals, and nothing about
/// the order's price or size.
pub fn trade_event(order_id: &str, last_qty: &str, cum_qty: &str, fee_asset: &str) -> Value {
    let cum = d(cum_qty);
    let price = d(PRICE);
    json!({
        "timestamp": now_rfc3339(), "order_status": "partially_filled", "exec_type": "trade",
        "order_userref": 0, "order_id": order_id, "exec_id": format!("{order_id}-{cum_qty}"),
        "trade_id": 1, "last_qty": number(last_qty), "last_price": number(PRICE),
        "liquidity_ind": "m", "cum_qty": number(cum_qty), "cum_cost": number(&(cum * price).to_string()),
        "avg_price": number(PRICE), "fee_usd_equiv": number("0.1"),
        "fees": [{"asset": fee_asset, "qty": number("0.1")}]
    })
}

pub fn filled_event(order_id: &str, cum_qty: &str) -> Value {
    json!({"timestamp": now_rfc3339(), "order_status": "filled", "exec_type": "filled",
        "order_userref": 0, "order_id": order_id, "cum_qty": number(cum_qty),
        "cum_cost": number(&(d(cum_qty) * d(PRICE)).to_string()), "avg_price": number(PRICE)})
}

pub fn canceled_event(order_id: &str) -> Value {
    json!({"timestamp": now_rfc3339(), "order_status": "canceled", "exec_type": "canceled",
        "order_userref": 0, "order_id": order_id, "reason": "User requested"})
}

/// The fake REST API and stream together, as the conformance suite drives them.
pub struct KrakenExchange {
    pub rest: FakeKraken,
    pub stream: FakeStream,
}

impl KrakenExchange {
    pub fn start() -> Self {
        let outbox: Outbox = Arc::new(Mutex::new(VecDeque::new()));
        let rest = FakeKraken::start(Arc::clone(&outbox));
        let stream = FakeStream::start(Arc::clone(&rest.state), outbox);
        Self { rest, stream }
    }

    /// Sends what Kraken would send for an order that reached `status` with `filled` done.
    fn filled_of(&self, id: &str) -> String {
        self.rest.with_state(|s| {
            s.orders
                .iter()
                .find(|o| o.txid == id)
                .map(|o| o.vol_exec.clone())
                .unwrap_or_default()
        })
    }

    fn announce(&self, id: &str, status: &str, filled: &str, before: &str) {
        let fee_asset = self.rest.with_state(|s| s.fee_asset.clone());
        let mut items = Vec::new();
        match kraken_status(status) {
            "canceled" => items.push(canceled_event(id)),
            _ if d(filled) > Decimal::ZERO => {
                let last = (d(filled) - d(before)).abs().to_string();
                let last = if last == "0" { filled.to_owned() } else { last };
                items.push(trade_event(id, &last, filled, &fee_asset));
                if status == "FILLED" {
                    items.push(filled_event(id, filled));
                }
            }
            _ => items.push(new_event(id)),
        }
        self.stream.push_update(&items);
    }
}

impl crate::testing::conformance::Exchange for KrakenExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Kraken
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(IBAN)
    }

    fn env(&self, clock: Arc<dyn crate::adapter::Clock>) -> crate::adapter::Env {
        crate::adapter::Env::default()
            .with_clock(clock)
            .with_loopback_base_url(self.rest.url())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(std::time::Duration::from_millis(5))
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
            *price = "90000.05".parse().expect("decimal");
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
            .with_state(|s| s.orders.iter().map(|o| o.txid.clone()).collect())
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, announce: bool) {
        let before = self.filled_of(id);
        self.rest.set_order(id, status, filled);
        if announce {
            self.announce(id, status, filled, &before);
        }
    }

    fn announce_again(&self, id: &str, status: &str, filled: &str) {
        let now = self.filled_of(id);
        self.announce(id, status, filled, &now);
    }

    fn cancel_will_fail_because_filled(&self) {
        // The order is already filled in the fake, so Kraken's "unknown order" is what it says.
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
