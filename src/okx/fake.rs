//! A stateful stand-in for OKX's v5 spot REST API and its private WebSocket (`orders` and
//! `account` channels), for tests. It keeps instruments, tickers, balances, orders and fills,
//! checks the key, the passphrase, the timestamp and the HMAC signature of every private request
//! and every WebSocket login the way OKX documents, and answers in the shapes of the published
//! specification. Behaviour switches let a test model what matters: an order accepted whose reply
//! is lost, a refusal, a rate limit, a revoked key, a key without the trade permission, a stream
//! that drops, goes silent or is closed for idleness.
//!
//! The shapes are **constructed from OKX's published specification, not captured from the live
//! service.** What the specification does not settle (and the choice made here) is said on the
//! items concerned. The signature is computed here with `ring` and not with the adapter's
//! `signer`, so a signer bug is caught and not mirrored.
//!
//! Matching is deliberately simple. A market order fills at once at the ticker's far side. A limit
//! order that crosses the ticker fills as a taker, up to the size shown at that side; one that does
//! not rests, and fills when a test moves the ticker through it ([`FakeOkx::set_ticker`]) or says
//! so ([`State::change_order`], [`State::fill_order`]). Order state, filled size, average price,
//! fees and fills are one record, read both by REST and by the WebSocket pushes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::hmac;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

use super::{FIELD_API_KEY, FIELD_PASSPHRASE, FIELD_SECRET_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

/// The key of the one credential every fake accepts (a UUID, as OKX's keys are).
pub const API_KEY: &str = "7f1c9a52-3b0e-4d8a-9c64-2e5b8d01a7f3";
/// Its secret key: 32 upper-case hexadecimal digits, as OKX's secrets are.
pub const SECRET_KEY: &str = "5C3D9A1E7B2F4086A9D1C0E3F57B2A64";
/// Its passphrase.
pub const PASSPHRASE: &str = "Fake-Passphrase-1";
/// The market the conformance orders are placed in.
pub const MARKET: &str = "BTC-USDT";
const PRICE: &str = "90000.0";
/// OKX closes a socket that saw no frame for this long (spec 5.2).
pub const IDLE_CLOSE: Duration = Duration::from_secs(30);
const IDLE_REASON: &str = "No data received in 30s.";
const ORDER_ID_BASE: u64 = 680_800_019_749_904_384;
const BILL_ID_BASE: u64 = 680_800_019_754_098_688;
const TRADE_ID_BASE: u64 = 744_876_980;
const TWO_HOURS_MS: i64 = 2 * 3_600_000;
const DAY_MS: i64 = 86_400_000;
const NO_SUCH_INSTRUMENT: &str = "Instrument ID, Instrument ID code, or Spread ID doesn't exist.";
const INST_TYPES: [&str; 5] = ["SPOT", "MARGIN", "SWAP", "FUTURES", "OPTION"];

/// The credentials of the one account the fake knows.
pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_SECRET_KEY, SECRET_KEY)
        .with(FIELD_PASSPHRASE, PASSPHRASE)
}

/// The account id (`uid`) OKX would report for `api_key`: 18 digits, the same every time.
pub fn uid_of(api_key: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in api_key.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (440_000_000_000_000_000 + hash % 100_000_000_000_000_000).to_string()
}

/// The base64 HMAC-SHA256 OKX expects (`secret` as text, the message as given), computed here with
/// `ring` and independent of the adapter's signer.
pub fn sign_text(secret: &str, message: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    STANDARD.encode(hmac::sign(&key, message.as_bytes()).as_ref())
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap_or_default()
}

/// A decimal as OKX writes it: plain digits, no trailing zeros, `0` for zero.
fn s(value: Decimal) -> String {
    if value.is_zero() {
        "0".to_owned()
    } else {
        value.normalize().to_string()
    }
}

/// A non-negative decimal in plain notation (no exponent, no sign), as the API takes them.
fn plain(text: &str) -> Option<Decimal> {
    let well_formed = !text.is_empty()
        && text != "."
        && text.matches('.').count() <= 1
        && text.bytes().all(|c| c.is_ascii_digit() || c == b'.');
    if well_formed { text.parse().ok() } else { None }
}

fn floor_to(value: Decimal, step: Decimal) -> Decimal {
    if step.is_zero() {
        value
    } else {
        (value / step).floor() * step
    }
}

fn digits(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

// ---- Records -----------------------------------------------------------------------------------

/// One row of `GET /public/instruments`. Sizes are text, as the API carries them.
#[derive(Clone, Debug)]
pub struct Instrument {
    pub inst_id: String,
    pub base: String,
    pub quote: String,
    pub tick_sz: String,
    pub lot_sz: String,
    pub min_sz: String,
    pub max_lmt_sz: String,
    /// Largest market order, in the quote currency (spec 4.1).
    pub max_mkt_sz: String,
    /// `live`, `suspend`, `preopen`, `post_only`, ...
    pub state: String,
    pub group_id: String,
    pub inst_id_code: u64,
}

impl Instrument {
    /// A live spot instrument `BASE-QUOTE` with the given increments.
    pub fn new(inst_id: &str, tick_sz: &str, lot_sz: &str, min_sz: &str, code: u64) -> Self {
        let (base, quote) = inst_id.split_once('-').unwrap_or((inst_id, ""));
        Self {
            inst_id: inst_id.to_owned(),
            base: base.to_owned(),
            quote: quote.to_owned(),
            tick_sz: tick_sz.to_owned(),
            lot_sz: lot_sz.to_owned(),
            min_sz: min_sz.to_owned(),
            max_lmt_sz: "9999999999".to_owned(),
            max_mkt_sz: "1000000".to_owned(),
            state: "live".to_owned(),
            group_id: "12".to_owned(),
            inst_id_code: code,
        }
    }

    #[must_use]
    pub fn in_state(mut self, state: &str) -> Self {
        self.state = state.to_owned();
        self
    }

    fn json(&self) -> Value {
        json!({
            "instId": self.inst_id, "instType": "SPOT", "baseCcy": self.base,
            "quoteCcy": self.quote, "tickSz": self.tick_sz, "lotSz": self.lot_sz,
            "minSz": self.min_sz, "maxLmtSz": self.max_lmt_sz, "maxMktSz": self.max_mkt_sz,
            "maxLmtAmt": "20000000", "maxMktAmt": "1000000", "state": self.state,
            "ruleType": "normal", "openType": "fix_price", "listTime": "1611907686000",
            "contTdSwTime": "", "groupId": self.group_id, "instIdCode": self.inst_id_code,
            "lever": "10", "floatPxLmtPct": "0.005", "maxPxLmtPct": "0.01",
            "tradeQuoteCcyList": [self.quote], "category": "1", "instCategory": "1",
            "alias": "", "ctVal": "", "ctMult": "", "ctType": "", "ctValCcy": "", "uly": "",
            "instFamily": "", "expTime": "", "settleCcy": "", "optType": "", "stk": ""
        })
    }
}

/// The best prices and the size shown at each, for one instrument.
#[derive(Clone, Copy, Debug)]
pub struct Ticker {
    pub last: Decimal,
    pub bid: Decimal,
    pub bid_sz: Decimal,
    pub ask: Decimal,
    pub ask_sz: Decimal,
}

impl Ticker {
    /// `size` is shown at both sides.
    pub fn new(last: &str, bid: &str, ask: &str, size: &str) -> Self {
        Self {
            last: d(last),
            bid: d(bid),
            bid_sz: d(size),
            ask: d(ask),
            ask_sz: d(size),
        }
    }
}

/// An order. `state` is OKX's: `live`, `partially_filled`, `filled`, `canceled`.
#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub ord_id: String,
    pub cl_ord_id: String,
    pub inst_id: String,
    pub side: String,
    /// `limit`, `market`, `post_only`, `ioc` or `fok`.
    pub ord_type: String,
    pub td_mode: String,
    /// `""` for a limit-type order; `base_ccy` or `quote_ccy` for a market order.
    pub tgt_ccy: String,
    /// As sent; `""` for a market order.
    pub px: String,
    /// As sent (in the quote currency for a market buy sized in quote).
    pub sz: String,
    pub state: String,
    pub acc_fill_sz: Decimal,
    pub avg_px: Decimal,
    /// The accumulated fee: negative when charged.
    pub fee: Decimal,
    pub fee_ccy: String,
    pub c_time: i64,
    pub u_time: i64,
    pub cancel_source: String,
    pub amend_source: String,
    pub tag: String,
}

impl FakeOrder {
    /// A live good-til-cancelled limit buy in [`MARKET`], as the fake would have made it.
    pub fn limit(ord_id: &str, cl_ord_id: &str, sz: &str, px: &str) -> Self {
        let now = SystemClock.now_ms();
        Self {
            ord_id: ord_id.to_owned(),
            cl_ord_id: cl_ord_id.to_owned(),
            inst_id: MARKET.to_owned(),
            side: "buy".to_owned(),
            ord_type: "limit".to_owned(),
            td_mode: "cash".to_owned(),
            tgt_ccy: String::new(),
            px: px.to_owned(),
            sz: sz.to_owned(),
            state: "live".to_owned(),
            acc_fill_sz: Decimal::ZERO,
            avg_px: Decimal::ZERO,
            fee: Decimal::ZERO,
            fee_ccy: "BTC".to_owned(),
            c_time: now,
            u_time: now,
            cancel_source: String::new(),
            amend_source: String::new(),
            tag: String::new(),
        }
    }

    /// Live or partially filled: it can still trade, and be cancelled or amended.
    pub fn active(&self) -> bool {
        matches!(self.state.as_str(), "live" | "partially_filled")
    }

    /// A market order sized in the base currency, or any other type of order.
    fn sized_in_base(&self) -> bool {
        self.ord_type != "market" || self.tgt_ccy == "base_ccy"
    }

    fn numeric_id(&self) -> u64 {
        self.ord_id.parse().unwrap_or(0)
    }
}

/// One trade of an order.
#[derive(Clone, Debug)]
pub struct FakeFill {
    pub trade_id: String,
    pub bill_id: String,
    pub ord_id: String,
    pub cl_ord_id: String,
    pub inst_id: String,
    pub side: String,
    pub px: Decimal,
    pub sz: Decimal,
    /// Negative: charged.
    pub fee: Decimal,
    pub fee_ccy: String,
    /// Negative, as the API writes rates.
    pub fee_rate: Decimal,
    /// `T` taker or `M` maker.
    pub exec_type: String,
    pub time_ms: i64,
    /// The order's `accFillSz` after this trade.
    pub cum_after: Decimal,
}

impl FakeFill {
    fn numeric_id(&self) -> u64 {
        self.bill_id.parse().unwrap_or(0)
    }
}

/// A refusal the next private request is made to give.
#[derive(Clone, Debug)]
pub enum Fault {
    /// `{"code","msg","data":[]}` with HTTP 200 (a request-level failure such as 50026).
    Error(String, String),
    /// A bare HTTP status with an empty JSON object as the body (500, 503, ...).
    Status(u16),
    /// An order-level failure as a write answers it: top-level code `1`, `data[0].sCode`.
    SCode(String, String),
}

/// What an amend push says about the amend it answers.
struct Amend {
    req_id: String,
    result: String,
    code: String,
    msg: String,
}

/// A refusal of an order request: `sCode`, `sMsg` and `subCode`.
struct Refusal {
    code: String,
    msg: String,
    sub: String,
}

fn refuse(code: &str, msg: &str) -> Refusal {
    Refusal {
        code: code.to_owned(),
        msg: msg.to_owned(),
        sub: String::new(),
    }
}

impl Refusal {
    fn sub(mut self, sub: &str) -> Self {
        sub.clone_into(&mut self.sub);
        self
    }
}

// ---- WebSocket hub -----------------------------------------------------------------------------

#[derive(Default)]
struct Conn {
    logged_in: bool,
    orders: bool,
    account: bool,
    outbox: VecDeque<String>,
    close: Option<(u16, String)>,
}

/// The sockets and what is queued for them. Kept inside [`State`] so that REST handlers and socket
/// threads share one lock.
#[derive(Default)]
pub struct Hub {
    next: u64,
    conns: BTreeMap<u64, Conn>,
    backlog_orders: Vec<String>,
    backlog_account: Vec<String>,
    backlog_raw: Vec<String>,
}

impl Hub {
    fn register(&mut self) -> u64 {
        self.next += 1;
        self.conns.insert(self.next, Conn::default());
        self.next
    }

    fn push_orders(&mut self, text: &str, hold: bool) {
        let mut any = false;
        for conn in self.conns.values_mut().filter(|c| c.orders) {
            conn.outbox.push_back(text.to_owned());
            any = true;
        }
        if !any && hold {
            self.backlog_orders.push(text.to_owned());
        }
    }

    fn push_account(&mut self, text: &str, hold: bool) {
        let mut any = false;
        for conn in self.conns.values_mut().filter(|c| c.account) {
            conn.outbox.push_back(text.to_owned());
            any = true;
        }
        if !any && hold {
            self.backlog_account.push(text.to_owned());
        }
    }

    fn push_raw(&mut self, text: &str, hold: bool) {
        let mut any = false;
        for conn in self.conns.values_mut().filter(|c| c.logged_in) {
            conn.outbox.push_back(text.to_owned());
            any = true;
        }
        if !any && hold {
            self.backlog_raw.push(text.to_owned());
        }
    }

    fn close_all(&mut self, code: u16, reason: &str) {
        for conn in self.conns.values_mut() {
            conn.close = Some((code, reason.to_owned()));
        }
    }

    /// Sockets that are logged in.
    pub fn logged_in(&self) -> usize {
        self.conns.values().filter(|c| c.logged_in).count()
    }

    /// Sockets subscribed to the `orders` channel.
    pub fn orders_subscribers(&self) -> usize {
        self.conns.values().filter(|c| c.orders).count()
    }

    /// Sockets subscribed to the `account` channel.
    pub fn account_subscribers(&self) -> usize {
        self.conns.values().filter(|c| c.account).count()
    }
}

// ---- State -------------------------------------------------------------------------------------

/// Everything the fake knows. Fields a test may set are public; counters are not.
pub struct State {
    /// The credential the fake accepts.
    pub api_key: String,
    pub secret: String,
    pub passphrase: String,
    /// `perm` of `/account/config`: what the key may do. Orders need `trade`.
    pub perm: String,
    /// `acctLv`: 1 spot, 2 futures, 3 multi-currency margin, 4 portfolio margin. 3 and 4 take
    /// `tdMode` `cross` for spot orders, 1 and 2 take `cash` (spec 6.2).
    pub acct_lv: u8,
    pub instruments: Vec<Instrument>,
    pub tickers: BTreeMap<String, Ticker>,
    /// `cashBal` per currency (what open orders freeze is derived, not stored).
    pub balances: BTreeMap<String, Decimal>,
    pub orders: Vec<FakeOrder>,
    pub fills: Vec<FakeFill>,
    /// Fee rates as positive magnitudes: `0.0008` is a 0.08% maker fee.
    pub maker_rate: Decimal,
    pub taker_rate: Decimal,
    /// How far OKX's clock is ahead of this computer's. Request timestamps are judged by it.
    pub clock_skew_ms: i64,
    /// The clock the client was given, when a test gave it one that can be moved: OKX's time
    /// follows it, so a jump of that clock (a sleep) is not read as the client's clock being wrong.
    pub client_clock: Option<Arc<dyn Clock>>,
    /// Answer every private request and every login as a deleted key would be (50119 / 60032).
    pub revoked: bool,
    /// Answer every private request as 50110 (the machine's IP is not whitelisted).
    pub ip_blocked: bool,
    /// Answer the next N private requests as the rate limit does (429, no `Retry-After`).
    pub rate_limit_next: usize,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next order as an account without the funds would be (51008).
    pub refuse_create: bool,
    /// Refuse every cancel as an order that is finished or unknown (51400).
    pub cancel_refused: bool,
    /// Answer the next order write (place, cancel, amend) with this, doing nothing.
    pub fault_for_next_write: Option<Fault>,
    /// Answer the next private request, whatever it is, with this, doing nothing.
    pub fault_for_next_request: Option<Fault>,
    /// The next amend is accepted (`sCode` 0) and then fails: `(code, msg)` on the push with
    /// `amendResult` -1 (or 1 with `cxlOnFail`, the order being cancelled).
    pub amend_fails_later: Option<(String, String)>,
    /// Push the `live` event when an order is created. Real OKX does; the conformance suite
    /// announces events itself, so this is off unless a test wants it.
    pub push_on_create: bool,
    /// Push the `canceled` event when a cancel request is accepted (same remark).
    pub push_on_cancel: bool,
    /// Push the amend's answer (`reqId`, `amendResult`). OKX gives the outcome nowhere else.
    pub push_on_amend: bool,
    /// A market order's push is the quirk of spec 5.4 rule 2: `state` filled, no `tradeId`,
    /// `fillSz` `0`, totals in `accFillSz`.
    pub market_push_without_trade: bool,
    /// Keep a push made while no socket is subscribed and send it to the next one that
    /// subscribes. OKX does not (no snapshot, spec 0.5); this only spares a test the race of
    /// announcing something before the adapter's subscription is acknowledged.
    pub hold_pushes_while_unsubscribed: bool,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
    /// `POST /trade/order` requests received, whatever they came to.
    pub order_posts: usize,
    /// The sockets and their queues.
    pub hub: Hub,
    next_order: u64,
    next_trade: u64,
    next_bill: u64,
}

impl Default for State {
    fn default() -> Self {
        let instruments = vec![
            Instrument::new("BTC-USDT", "0.1", "0.00000001", "0.00001", 3),
            Instrument::new("ETH-USDT", "0.01", "0.000001", "0.0001", 4),
            Instrument::new("SOL-USDT", "0.01", "0.000001", "0.01", 5),
            Instrument::new("DOGE-USDT", "0.00001", "0.000001", "10", 6),
            // Whole coins only, ten-decimal tick (spec 4.1).
            Instrument::new("PEPE-USDT", "0.0000000001", "1", "100000", 7),
            Instrument::new("SHIB-USDT", "0.000000001", "1", "100000", 8).in_state("suspend"),
        ];
        let tickers = [
            ("BTC-USDT", Ticker::new(PRICE, "89999.9", "90000.1", "2.5")),
            (
                "ETH-USDT",
                Ticker::new("3000.00", "2999.99", "3000.01", "40"),
            ),
            ("SOL-USDT", Ticker::new("150.00", "149.99", "150.01", "800")),
            (
                "DOGE-USDT",
                Ticker::new("0.2", "0.19999", "0.20001", "900000"),
            ),
            (
                "PEPE-USDT",
                Ticker::new("0.0000035706", "0.0000035705", "0.0000035707", "900000000"),
            ),
            (
                "SHIB-USDT",
                Ticker::new("0.00001", "0.000009999", "0.000010001", "900000000"),
            ),
        ]
        .into_iter()
        .map(|(id, ticker)| (id.to_owned(), ticker))
        .collect();
        let balances = [
            ("USDT", "10000"),
            ("BTC", "0.6"),
            ("ETH", "2"),
            ("PEPE", "2000000"),
        ]
        .into_iter()
        .map(|(ccy, amount)| (ccy.to_owned(), d(amount)))
        .collect();
        Self {
            api_key: API_KEY.to_owned(),
            secret: SECRET_KEY.to_owned(),
            passphrase: PASSPHRASE.to_owned(),
            perm: "read_only,trade".to_owned(),
            acct_lv: 1,
            instruments,
            tickers,
            balances,
            orders: Vec::new(),
            fills: Vec::new(),
            maker_rate: d("0.0008"),
            taker_rate: d("0.001"),
            clock_skew_ms: 0,
            client_clock: None,
            revoked: false,
            ip_blocked: false,
            rate_limit_next: 0,
            drop_reply_after_create: false,
            refuse_create: false,
            cancel_refused: false,
            fault_for_next_write: None,
            fault_for_next_request: None,
            amend_fails_later: None,
            push_on_create: false,
            push_on_cancel: false,
            push_on_amend: true,
            market_push_without_trade: false,
            hold_pushes_while_unsubscribed: true,
            requests_seen: Vec::new(),
            order_posts: 0,
            hub: Hub::default(),
            next_order: 0,
            next_trade: 0,
            next_bill: 0,
        }
    }
}

/// How a row is written: the REST way or the WebSocket way (they differ, spec 5.4).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wire {
    Rest,
    Ws,
}

impl State {
    /// OKX's clock, in milliseconds.
    pub fn now_ms(&self) -> i64 {
        self.client_clock
            .as_ref()
            .map_or_else(|| SystemClock.now_ms(), |clock| clock.now_ms())
            + self.clock_skew_ms
    }

    /// The account id these credentials trade in.
    pub fn uid(&self) -> String {
        uid_of(&self.api_key)
    }

    pub fn instrument(&self, inst_id: &str) -> Option<&Instrument> {
        self.instruments.iter().find(|i| i.inst_id == inst_id)
    }

    fn can_trade(&self) -> bool {
        self.perm.split(',').any(|p| p.trim() == "trade")
    }

    fn next_ord_id(&mut self) -> String {
        self.next_order += 1;
        (ORDER_ID_BASE + self.next_order * 65_537).to_string()
    }

    /// `ord_id` is OKX's number, or the adapter's `INSTID:number` for it (the conformance suite
    /// names an order by the id the adapter reported).
    fn order_index(&self, ord_id: &str) -> Option<usize> {
        let number = ord_id.rsplit_once(':').map_or(ord_id, |(_, n)| n);
        self.orders.iter().position(|o| o.ord_id == number)
    }

    /// The order a request names: by `ordId`, or by `clOrdId` (a pending one first, else the
    /// latest of them).
    fn find_order(&self, inst_id: &str, ord_id: &str, cl_ord_id: &str) -> Option<usize> {
        if !ord_id.is_empty() {
            return self
                .orders
                .iter()
                .position(|o| o.ord_id == ord_id && o.inst_id == inst_id);
        }
        let named: Vec<(usize, &FakeOrder)> = self
            .orders
            .iter()
            .enumerate()
            .filter(|(_, o)| o.cl_ord_id == cl_ord_id && o.inst_id == inst_id)
            .collect();
        let latest = |pending_only: bool| {
            named
                .iter()
                .filter(|(_, o)| !pending_only || o.active())
                .max_by_key(|(_, o)| o.numeric_id())
                .map(|(i, _)| *i)
        };
        latest(true).or_else(|| latest(false))
    }

    /// A cancelled order that never traded disappears from history two hours later (spec 0.10).
    fn forgotten(&self, order: &FakeOrder) -> bool {
        order.state == "canceled"
            && order.acc_fill_sz.is_zero()
            && self.now_ms() - order.u_time > TWO_HOURS_MS
    }

    /// What open orders hold back from `ccy`.
    pub fn frozen(&self, ccy: &str) -> Decimal {
        self.orders
            .iter()
            .filter(|o| o.active() && o.ord_type != "market")
            .filter_map(|o| {
                let inst = self.instrument(&o.inst_id)?;
                let remaining = d(&o.sz) - o.acc_fill_sz;
                if o.side == "buy" && inst.quote == ccy {
                    Some(d(&o.px) * remaining)
                } else if o.side == "sell" && inst.base == ccy {
                    Some(remaining)
                } else {
                    None
                }
            })
            .sum()
    }

    pub fn cash(&self, ccy: &str) -> Decimal {
        self.balances.get(ccy).copied().unwrap_or_default()
    }

    pub fn available(&self, ccy: &str) -> Decimal {
        self.cash(ccy) - self.frozen(ccy)
    }

    fn usd_of(&self, ccy: &str, amount: Decimal) -> Decimal {
        if ccy == "USDT" || ccy == "USDC" {
            return amount;
        }
        self.tickers
            .get(&format!("{ccy}-USDT"))
            .map_or(Decimal::ZERO, |t| t.last * amount)
    }

    /// One currency of the `details` array of `/account/balance` and the `account` channel.
    fn balance_detail(&self, ccy: &str) -> Value {
        let cash = self.cash(ccy);
        let frozen = self.frozen(ccy);
        let available = cash - frozen;
        let usd = self.usd_of(ccy, cash).round_dp(2);
        json!({
            "ccy": ccy, "eq": s(cash), "cashBal": s(cash), "availBal": s(available),
            "availEq": s(available), "frozenBal": s(frozen), "ordFrozen": s(frozen),
            "eqUsd": s(usd), "disEq": s(usd), "liab": "0", "upl": "0",
            "interest": "0", "isoEq": "0", "fixedBal": "0", "maxLoan": "0", "twap": "0",
            "spotBal": "", "spotInUseAmt": "", "coinUsdPrice": s(self.usd_of(ccy, Decimal::ONE)),
            "uTime": self.now_ms().to_string()
        })
    }

    /// The `data[0]` of `/account/balance` or an `account` push, with `details` for `ccys`.
    fn account_data(&self, ccys: &[String]) -> Value {
        let total: Decimal = self
            .balances
            .iter()
            .map(|(ccy, cash)| self.usd_of(ccy, *cash))
            .sum();
        json!({
            "uTime": self.now_ms().to_string(), "totalEq": s(total.round_dp(2)), "adjEq": "",
            "availEq": "", "isoEq": "0", "ordFroz": "", "imr": "", "mmr": "", "borrowFroz": "",
            "mgnRatio": "", "notionalUsd": "", "upl": "0",
            "details": ccys.iter().map(|c| self.balance_detail(c)).collect::<Vec<_>>()
        })
    }

    /// Currencies with a balance or something frozen, as `/account/balance` lists them.
    fn held_currencies(&self) -> Vec<String> {
        self.balances
            .iter()
            .filter(|(ccy, cash)| !cash.is_zero() || !self.frozen(ccy).is_zero())
            .map(|(ccy, _)| ccy.clone())
            .collect()
    }

    // ---- rows ----

    fn order_row(&self, order: &FakeOrder, wire: Wire, fill: Option<&FakeFill>) -> Value {
        let (base, quote) = self.instrument(&order.inst_id).map_or_else(
            || (String::new(), String::new()),
            |i| (i.base.clone(), i.quote.clone()),
        );
        let other = if order.fee_ccy == base { &quote } else { &base };
        let ws = wire == Wire::Ws;
        let avg_px = if order.acc_fill_sz.is_zero() {
            if ws { "0".to_owned() } else { String::new() }
        } else {
            s(order.avg_px)
        };
        let mut row = json!({
            "instType": "SPOT", "instId": order.inst_id, "ordId": order.ord_id,
            "clOrdId": order.cl_ord_id, "tag": order.tag, "ordType": order.ord_type,
            "side": order.side, "tdMode": order.td_mode, "tgtCcy": order.tgt_ccy,
            "px": order.px, "sz": order.sz, "state": order.state,
            "cTime": order.c_time.to_string(), "uTime": order.u_time.to_string(),
            "accFillSz": s(order.acc_fill_sz), "avgPx": avg_px, "fee": s(order.fee),
            "feeCcy": order.fee_ccy, "rebate": "0", "rebateCcy": other,
            "cancelSource": order.cancel_source, "amendSource": order.amend_source,
            "category": "normal", "source": "", "stpMode": "", "reduceOnly": "false",
            "pnl": "0", "isTpLimit": "false", "attachAlgoOrds": [],
            "linkedAlgoOrd": {"algoId": ""}, "tradeQuoteCcy": quote,
            "posSide": if ws { "" } else { "net" }, "lever": if ws { "0" } else { "" },
            "ccy": ""
        });
        if ws {
            let last_price = self
                .tickers
                .get(&order.inst_id)
                .map_or_else(String::new, |t| s(t.last));
            row["amendResult"] = json!("");
            row["reqId"] = json!("");
            row["code"] = json!("0");
            row["msg"] = json!("");
            row["lastPx"] = json!(last_price);
            row["notionalUsd"] = json!("");
            row["fillNotionalUsd"] = json!("");
            match fill {
                Some(f) => {
                    row["fillPx"] = json!(s(f.px));
                    row["fillSz"] = json!(s(f.sz));
                    row["fillTime"] = json!(f.time_ms.to_string());
                    row["tradeId"] = json!(f.trade_id);
                    row["fillFee"] = json!(s(f.fee));
                    row["fillFeeCcy"] = json!(f.fee_ccy);
                    row["execType"] = json!(f.exec_type);
                }
                None => {
                    row["fillPx"] = json!("");
                    row["fillSz"] = json!("0");
                    row["fillTime"] = json!("");
                    row["tradeId"] = json!("");
                    row["fillFee"] = json!("0");
                    row["fillFeeCcy"] = json!("");
                    row["execType"] = json!("");
                }
            }
        } else {
            row["cancelSourceReason"] = json!(cancel_reason(&order.cancel_source));
            let last = self.fills.iter().rev().find(|f| f.ord_id == order.ord_id);
            row["fillPx"] = json!(last.map_or_else(String::new, |f| s(f.px)));
            row["fillSz"] = json!(last.map_or_else(String::new, |f| s(f.sz)));
            row["fillTime"] = json!(last.map_or_else(String::new, |f| f.time_ms.to_string()));
            row["tradeId"] = json!(last.map_or_else(String::new, |f| f.trade_id.clone()));
        }
        row
    }

    fn fill_row(&self, fill: &FakeFill) -> Value {
        let quote = self
            .instrument(&fill.inst_id)
            .map(|i| i.quote.clone())
            .unwrap_or_default();
        json!({
            "instType": "SPOT", "instId": fill.inst_id, "side": fill.side, "ordId": fill.ord_id,
            "clOrdId": fill.cl_ord_id, "tradeId": fill.trade_id, "billId": fill.bill_id,
            "fillPx": s(fill.px), "fillSz": s(fill.sz), "fee": s(fill.fee), "feeCcy": fill.fee_ccy,
            "feeRate": s(fill.fee_rate), "execType": fill.exec_type,
            "subType": if fill.side == "buy" { "1" } else { "2" },
            "fillTime": fill.time_ms.to_string(), "ts": fill.time_ms.to_string(), "tag": "",
            "posSide": "net", "fillPnl": "0", "tradeQuoteCcy": quote
        })
    }

    // ---- pushes ----

    fn orders_push(&self, order: &FakeOrder, row: Value) -> String {
        json!({
            "arg": {"channel": "orders", "instType": "SPOT", "instId": order.inst_id,
                "uid": self.uid()},
            "data": [row]
        })
        .to_string()
    }

    /// Pushes an order's state to the `orders` channel (and its currencies to `account`).
    /// `fill` is the trade that caused it, if one did.
    fn emit_order(&mut self, idx: usize, fill: Option<usize>, amend: Option<&Amend>) {
        let order = &self.orders[idx];
        let mut row = self.order_row(order, Wire::Ws, fill.map(|f| &self.fills[f]));
        if let Some(amend) = amend {
            row["reqId"] = json!(amend.req_id);
            row["amendResult"] = json!(amend.result);
            row["code"] = json!(amend.code);
            row["msg"] = json!(amend.msg);
        }
        let text = self.orders_push(order, row);
        let ccys: Vec<String> = self
            .instrument(&order.inst_id)
            .map(|i| vec![i.base.clone(), i.quote.clone()])
            .unwrap_or_default();
        let hold = self.hold_pushes_while_unsubscribed;
        self.hub.push_orders(&text, hold);
        self.emit_account(&ccys);
    }

    fn emit_account(&mut self, ccys: &[String]) {
        let text = json!({
            "arg": {"channel": "account", "uid": self.uid()},
            "eventType": "event_update",
            "data": [self.account_data(ccys)]
        })
        .to_string();
        let hold = self.hold_pushes_while_unsubscribed;
        self.hub.push_account(&text, hold);
    }

    // ---- trading ----

    /// Records a trade of `sz` at `px` for order `idx`, moving the balances. Returns the trade's
    /// index in `fills`. Sets the order partially filled, or filled when a base-sized order is
    /// complete; the caller settles a market order sized in quote.
    fn fill(&mut self, idx: usize, px: Decimal, sz: Decimal, exec_type: &str) -> usize {
        let now = self.now_ms();
        self.next_trade += 1;
        self.next_bill += 1;
        let trade_id = (TRADE_ID_BASE + self.next_trade).to_string();
        let bill_id = (BILL_ID_BASE + self.next_bill * 131_071).to_string();
        let rate = if exec_type == "T" {
            self.taker_rate
        } else {
            self.maker_rate
        };
        let (base, quote) = self
            .instrument(&self.orders[idx].inst_id)
            .map(|i| (i.base.clone(), i.quote.clone()))
            .unwrap_or_default();
        let order = &mut self.orders[idx];
        let buy = order.side == "buy";
        // Buys pay the fee in what they receive (base), sells in quote (spec 6.6).
        let (fee, fee_ccy) = if buy {
            (-(rate * sz).round_dp(8), base.clone())
        } else {
            (-(rate * px * sz).round_dp(8), quote.clone())
        };
        let previous = order.acc_fill_sz;
        order.acc_fill_sz += sz;
        order.avg_px = (order.avg_px * previous + px * sz) / order.acc_fill_sz;
        order.fee += fee;
        order.fee_ccy.clone_from(&fee_ccy);
        order.u_time = now;
        order.state = if order.sized_in_base() && order.acc_fill_sz >= d(&order.sz) {
            "filled"
        } else {
            "partially_filled"
        }
        .to_owned();
        let fill = FakeFill {
            trade_id,
            bill_id,
            ord_id: order.ord_id.clone(),
            cl_ord_id: order.cl_ord_id.clone(),
            inst_id: order.inst_id.clone(),
            side: order.side.clone(),
            px,
            sz,
            fee,
            fee_ccy,
            fee_rate: -rate,
            exec_type: exec_type.to_owned(),
            time_ms: now,
            cum_after: order.acc_fill_sz,
        };
        if buy {
            *self.balances.entry(quote).or_default() -= px * sz;
            *self.balances.entry(base).or_default() += sz + fee;
        } else {
            *self.balances.entry(base).or_default() -= sz;
            *self.balances.entry(quote).or_default() += px * sz + fee;
        }
        self.fills.push(fill);
        self.fills.len() - 1
    }

    fn cancel(&mut self, idx: usize, source: &str) {
        let now = self.now_ms();
        let order = &mut self.orders[idx];
        order.state = "canceled".to_owned();
        order.cancel_source = source.to_owned();
        order.u_time = now;
    }

    /// Fills order `idx` if the ticker crosses its price: as a taker at the far side's price, up to
    /// the size shown there, or as a maker at its own price (the market came to it).
    fn cross(&mut self, idx: usize, as_taker: bool) {
        let order = &self.orders[idx];
        if !order.active() || order.ord_type == "market" {
            return;
        }
        let Some(ticker) = self.tickers.get(&order.inst_id).copied() else {
            return;
        };
        let (px, buy) = (d(&order.px), order.side == "buy");
        let remaining = d(&order.sz) - order.acc_fill_sz;
        let crossing = if buy {
            px >= ticker.ask
        } else {
            px <= ticker.bid
        };
        if !crossing || remaining <= Decimal::ZERO {
            return;
        }
        let (fill_px, depth) = match (as_taker, buy) {
            (false, _) => (px, remaining),
            (true, true) => (ticker.ask, ticker.ask_sz),
            (true, false) => (ticker.bid, ticker.bid_sz),
        };
        let qty = remaining.min(depth);
        if qty <= Decimal::ZERO {
            return;
        }
        let f = self.fill(idx, fill_px, qty, if as_taker { "T" } else { "M" });
        self.emit_order(idx, Some(f), None);
    }

    /// Moves an instrument's prices, and fills the resting orders that they now cross.
    pub fn set_ticker(&mut self, inst_id: &str, ticker: Ticker) {
        self.tickers.insert(inst_id.to_owned(), ticker);
        for idx in 0..self.orders.len() {
            if self.orders[idx].inst_id == inst_id {
                self.cross(idx, false);
            }
        }
    }

    /// Adds an order as it stands, with no balance change and no push (a test's seed).
    pub fn add_order(&mut self, order: FakeOrder) {
        self.orders.push(order);
    }

    /// A trade of `sz` at `px` for the order, a maker's: records it, moves the balances and, with
    /// `push`, tells the `orders` and `account` channels.
    pub fn fill_order(&mut self, ord_id: &str, sz: Decimal, px: Decimal, push: bool) {
        let idx = self.order_index(ord_id).expect("a known order");
        let f = self.fill(idx, px, sz, "M");
        if push {
            self.emit_order(idx, Some(f), None);
        }
    }

    /// Changes an order as an exchange would have (the conformance suite's words): `OPEN` with
    /// the cumulative `filled` size, `FILLED`, or `CANCELLED`. A growing `filled` is a maker trade
    /// at the order's price. With `announce` the change is pushed, otherwise only REST shows it.
    pub fn change_order(&mut self, ord_id: &str, status: &str, filled: &str, announce: bool) {
        let idx = self.order_index(ord_id).expect("a known order");
        let mut trade = None;
        if matches!(status, "CANCELLED" | "CANCELED") {
            if self.orders[idx].active() {
                self.cancel(idx, "1");
            }
        } else {
            let order = &self.orders[idx];
            let missing = d(filled) - order.acc_fill_sz;
            if missing > Decimal::ZERO {
                let px = if order.px.is_empty() {
                    self.tickers
                        .get(&order.inst_id)
                        .map_or_else(|| d(PRICE), |t| t.last)
                } else {
                    d(&order.px)
                };
                trade = Some(self.fill(idx, px, missing, "M"));
            }
            let order = &mut self.orders[idx];
            if status == "FILLED" {
                order.state = "filled".to_owned();
            } else if order.acc_fill_sz.is_zero() {
                order.state = "live".to_owned();
            } else if order.active() {
                order.state = "partially_filled".to_owned();
            }
        }
        if announce {
            self.emit_order(idx, trade, None);
        }
    }

    /// Pushes, once more, what the stream would say of an order that had reached `status` with
    /// `filled` traded: a duplicate of an earlier event (the trade that brought it to `filled` is
    /// repeated with its own `tradeId`), or a stale one (no trade matches: no `tradeId`).
    pub fn announce_again(&mut self, ord_id: &str, status: &str, filled: &str) {
        let idx = self.order_index(ord_id).expect("a known order");
        let cumulative = d(filled);
        let trade = self
            .fills
            .iter()
            .position(|f| f.ord_id == ord_id && f.cum_after == cumulative);
        let mut order = self.orders[idx].clone();
        order.acc_fill_sz = cumulative;
        let mine: Vec<&FakeFill> = self
            .fills
            .iter()
            .filter(|f| f.ord_id == ord_id && f.cum_after <= cumulative)
            .collect();
        order.fee = mine.iter().map(|f| f.fee).sum();
        if let Some(last) = mine.last() {
            order.avg_px = last.px;
        }
        order.state = match status {
            "FILLED" => "filled",
            "CANCELLED" | "CANCELED" => "canceled",
            _ if cumulative.is_zero() => "live",
            _ => "partially_filled",
        }
        .to_owned();
        if order.state == "canceled" && order.cancel_source.is_empty() {
            order.cancel_source = "1".to_owned();
        }
        let row = self.order_row(&order, Wire::Ws, trade.map(|t| &self.fills[t]));
        let text = self.orders_push(&order, row);
        let hold = self.hold_pushes_while_unsubscribed;
        self.hub.push_orders(&text, hold);
    }
}

fn cancel_reason(source: &str) -> &'static str {
    match source {
        "0" => "Cancelled by system",
        "1" => "Cancelled by user",
        "13" => "FOK order was not fully filled",
        "14" => "IOC order was partially cancelled",
        "31" => "Post only order would take liquidity",
        _ => "",
    }
}

// ---- Time --------------------------------------------------------------------------------------

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-12-14T17:59:15.123Z` or `2026-12-14T17:59:15Z`, and nothing else (spec 2): epoch
/// seconds, microseconds, an offset or a lower-case `z` are all refused.
fn parse_iso_ms(text: &str) -> Option<i64> {
    if !text.is_ascii() {
        return None;
    }
    let bytes = text.as_bytes();
    let millis = match bytes.len() {
        20 if bytes[19] == b'Z' => 0,
        24 if bytes[19] == b'.' && bytes[23] == b'Z' => digits(&text[20..23])?,
        _ => return None,
    };
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = digits(&text[0..4])?;
    let month = digits(&text[5..7])?;
    let day = digits(&text[8..10])?;
    let hour = digits(&text[11..13])?;
    let minute = digits(&text[14..16])?;
    let second = digits(&text[17..19])?;
    let valid = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    valid.then(|| {
        let days = days_from_civil(year, month, day);
        (((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + millis
    })
}

// ---- REST --------------------------------------------------------------------------------------

/// OKX's auth errors: no `data` field (spec 0.2).
fn auth_error(status: u16, code: &str, msg: &str) -> Reply {
    Reply::json(status, json!({"msg": msg, "code": code}).to_string())
}

fn ok(data: Value) -> Reply {
    Reply::json(
        200,
        json!({"code": "0", "msg": "", "data": data}).to_string(),
    )
}

fn failure(status: u16, code: &str, msg: &str) -> Reply {
    Reply::json(
        status,
        json!({"code": code, "data": [], "msg": msg}).to_string(),
    )
}

fn micros() -> String {
    (SystemClock.now_ms() * 1000).to_string()
}

fn write_reply(code: &str, row: Value) -> Reply {
    Reply::json(
        200,
        json!({"code": code, "msg": "", "data": [row], "inTime": micros(), "outTime": micros()})
            .to_string(),
    )
}

fn write_row(cl_ord_id: &str, ord_id: &str, now: i64, code: &str, msg: &str, sub: &str) -> Value {
    json!({"clOrdId": cl_ord_id, "ordId": ord_id, "tag": "", "ts": now.to_string(),
        "sCode": code, "sMsg": msg, "subCode": sub})
}

fn write_failed(cl_ord_id: &str, now: i64, refusal: &Refusal) -> Reply {
    write_reply(
        "1",
        write_row(
            cl_ord_id,
            "",
            now,
            &refusal.code,
            &refusal.msg,
            &refusal.sub,
        ),
    )
}

fn fault_reply(fault: &Fault, cl_ord_id: &str, now: i64) -> Reply {
    match fault {
        Fault::Error(code, msg) => failure(200, code, msg),
        Fault::Status(status) => Reply::json(*status, "{}"),
        Fault::SCode(code, msg) => write_failed(cl_ord_id, now, &refuse(code, msg)),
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

fn parse_query(text: &str) -> HashMap<String, String> {
    text.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode_component(k), decode_component(v)))
        .collect()
}

const PUBLIC_GET: [&str; 4] = [
    "/api/v5/public/time",
    "/api/v5/public/instruments",
    "/api/v5/market/ticker",
    "/api/v5/market/tickers",
];
const PRIVATE_GET: [&str; 10] = [
    "/api/v5/account/config",
    "/api/v5/account/balance",
    "/api/v5/account/trade-fee",
    "/api/v5/account/instruments",
    "/api/v5/trade/order",
    "/api/v5/trade/orders-pending",
    "/api/v5/trade/orders-history",
    "/api/v5/trade/orders-history-archive",
    "/api/v5/trade/fills",
    "/api/v5/trade/fills-history",
];
const PRIVATE_POST: [&str; 3] = [
    "/api/v5/trade/order",
    "/api/v5/trade/cancel-order",
    "/api/v5/trade/amend-order",
];

/// Checks a private request in the order OKX does (spec 2): content type, the four headers, the
/// timestamp's format and its distance from OKX's clock, the key, the signature, the passphrase.
fn authenticate(state: &State, request: &RecordedRequest, now: i64) -> Result<(), Reply> {
    if request.method == "POST" {
        let content_type = request
            .header("content-type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.starts_with("application/json") {
            return Err(auth_error(
                400,
                "50006",
                "Invalid Content-Type, please use the application/json format",
            ));
        }
    }
    for (header, code, name) in [
        ("ok-access-key", "50103", "OK-ACCESS-KEY"),
        ("ok-access-passphrase", "50104", "OK-ACCESS-PASSPHRASE"),
        ("ok-access-sign", "50106", "OK-ACCESS-SIGN"),
        ("ok-access-timestamp", "50107", "OK-ACCESS-TIMESTAMP"),
    ] {
        if request.header(header).is_none_or(str::is_empty) {
            return Err(auth_error(
                401,
                code,
                &format!("Request header {name} can not be empty."),
            ));
        }
    }
    let header = |name: &str| request.header(name).unwrap_or_default();
    let timestamp = header("ok-access-timestamp");
    match parse_iso_ms(timestamp) {
        Some(ms) if (now - ms).abs() <= 30_000 => {}
        Some(_) => return Err(auth_error(401, "50102", "Timestamp request expired")),
        // An epoch in milliseconds is read as a time, and a far-off one (spec 2).
        None if timestamp.len() == 13 && digits(timestamp).is_some() => {
            return Err(auth_error(401, "50102", "Timestamp request expired"));
        }
        None => return Err(auth_error(401, "50112", "Invalid OK-ACCESS-TIMESTAMP")),
    }
    if header("ok-access-key") != state.api_key || state.revoked {
        return Err(auth_error(401, "50119", "API key doesn't exist"));
    }
    let prehash = format!(
        "{timestamp}{}{}{}",
        request.method, request.target, request.body
    );
    if header("ok-access-sign") != sign_text(&state.secret, &prehash) {
        return Err(auth_error(401, "50113", "Invalid Sign"));
    }
    if header("ok-access-passphrase") != state.passphrase {
        return Err(auth_error(401, "50105", "Invalid OK-ACCESS-PASSPHRASE"));
    }
    if state.ip_blocked {
        return Err(auth_error(
            401,
            "50110",
            "Your IP 127.0.0.1 is not included in your API key's IP whitelist.",
        ));
    }
    Ok(())
}

fn route(state: &mut State, request: &RecordedRequest) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    state.requests_seen.push(format!("{method} {path}"));
    if method == "POST" && path == "/api/v5/trade/order" {
        state.order_posts += 1;
    }
    let now = state.now_ms();
    let query = parse_query(request.query());
    let public_get = PUBLIC_GET.contains(&path);
    let private_get = PRIVATE_GET.contains(&path);
    let private_post = PRIVATE_POST.contains(&path);
    if !(public_get || private_get || private_post) {
        // The website's page, not JSON (spec 2).
        return Reply::Respond {
            status: 200,
            headers: vec![("Content-Type".to_owned(), "text/html".to_owned())],
            body: "<html><body>Not found</body></html>".to_owned(),
            delay: None,
        };
    }
    let allowed = match method {
        "GET" => public_get || private_get,
        "POST" => private_post,
        _ => false,
    };
    if !allowed {
        return failure(405, "50115", "Invalid request type");
    }
    if public_get {
        return match path {
            "/api/v5/public/time" => ok(json!([{"ts": now.to_string()}])),
            "/api/v5/public/instruments" => instruments(state, &query),
            "/api/v5/market/ticker" => ticker(state, &query, now),
            _ => tickers(state, &query, now),
        };
    }
    if let Err(refused) = authenticate(state, request, now) {
        return refused;
    }
    if state.rate_limit_next > 0 {
        state.rate_limit_next -= 1;
        return Reply::json(
            429,
            json!({"msg": "Too Many Requests", "code": "50011"}).to_string(),
        );
    }
    if let Some(fault) = state.fault_for_next_request.take() {
        return fault_reply(&fault, "", now);
    }
    if method == "POST" {
        return write_route(state, request, now);
    }
    match path {
        "/api/v5/account/config" => account_config(state),
        "/api/v5/account/balance" => account_balance(state, &query),
        "/api/v5/account/trade-fee" => trade_fee(state, &query, now),
        "/api/v5/account/instruments" => instruments(state, &query),
        "/api/v5/trade/order" => get_order(state, &query),
        "/api/v5/trade/orders-pending" => orders_pending(state, &query),
        "/api/v5/trade/orders-history" => orders_history(state, &query, 7 * DAY_MS),
        "/api/v5/trade/orders-history-archive" => orders_history(state, &query, 90 * DAY_MS),
        "/api/v5/trade/fills" => fills(state, &query, 3 * DAY_MS, false),
        _ => fills(state, &query, 90 * DAY_MS, true),
    }
}

fn write_route(state: &mut State, request: &RecordedRequest, now: i64) -> Reply {
    let body = parse_body(&request.body);
    if let Some(fault) = state.fault_for_next_write.take() {
        let cl_ord_id = body
            .as_ref()
            .map(|b| text(b, "clOrdId"))
            .unwrap_or_default();
        return fault_reply(&fault, &cl_ord_id, now);
    }
    if !state.can_trade() {
        return failure(
            200,
            "50120",
            "API key doesn't have permission to use this function",
        );
    }
    let body = match body {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    match request.path() {
        "/api/v5/trade/order" => place_order(state, now, &body),
        "/api/v5/trade/cancel-order" => cancel_order(state, now, &body),
        _ => amend_order(state, now, &body),
    }
}

fn parse_body(text: &str) -> Result<Map<String, Value>, Reply> {
    if text.trim().is_empty() {
        return Err(failure(400, "50000", "Body can not be empty"));
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(failure(400, "50002", "Json syntax error")),
    }
}

fn inst_type(query: &HashMap<String, String>) -> Result<&str, Reply> {
    match query.get("instType").filter(|v| !v.is_empty()) {
        None => Err(failure(
            400,
            "50014",
            "Parameter instType can not be empty.",
        )),
        Some(kind) if INST_TYPES.contains(&kind.as_str()) => Ok(kind),
        Some(_) => Err(failure(400, "51000", "Parameter instType error")),
    }
}

fn instruments(state: &State, query: &HashMap<String, String>) -> Reply {
    let kind = match inst_type(query) {
        Ok(kind) => kind,
        Err(reply) => return reply,
    };
    if kind != "SPOT" {
        return ok(json!([]));
    }
    match query.get("instId").filter(|v| !v.is_empty()) {
        Some(id) => match state.instrument(id) {
            Some(instrument) => ok(json!([instrument.json()])),
            None => failure(200, "51001", NO_SUCH_INSTRUMENT),
        },
        None => ok(Value::Array(
            state.instruments.iter().map(Instrument::json).collect(),
        )),
    }
}

fn ticker_json(inst_id: &str, ticker: &Ticker, now: i64) -> Value {
    json!({
        "instType": "SPOT", "instId": inst_id, "last": s(ticker.last), "lastSz": "0.001",
        "askPx": s(ticker.ask), "askSz": s(ticker.ask_sz), "bidPx": s(ticker.bid),
        "bidSz": s(ticker.bid_sz), "open24h": s(ticker.last), "high24h": s(ticker.last),
        "low24h": s(ticker.last), "volCcy24h": "345591905.681558114", "vol24h": "7317.98474417",
        "ts": now.to_string(), "sodUtc0": s(ticker.last), "sodUtc8": s(ticker.last)
    })
}

fn ticker(state: &State, query: &HashMap<String, String>, now: i64) -> Reply {
    let Some(id) = query.get("instId").filter(|v| !v.is_empty()) else {
        return failure(400, "50014", "Parameter instId can not be empty.");
    };
    match state.tickers.get(id) {
        Some(ticker) => ok(json!([ticker_json(id, ticker, now)])),
        None => failure(200, "51001", NO_SUCH_INSTRUMENT),
    }
}

fn tickers(state: &State, query: &HashMap<String, String>, now: i64) -> Reply {
    let kind = match inst_type(query) {
        Ok(kind) => kind,
        Err(reply) => return reply,
    };
    if kind != "SPOT" {
        return ok(json!([]));
    }
    ok(Value::Array(
        state
            .tickers
            .iter()
            .map(|(id, ticker)| ticker_json(id, ticker, now))
            .collect(),
    ))
}

fn account_config(state: &State) -> Reply {
    let uid = state.uid();
    ok(json!([{
        "uid": uid, "mainUid": uid, "acctLv": state.acct_lv.to_string(),
        "posMode": "long_short_mode", "perm": state.perm, "label": "fake test key", "ip": "",
        "type": "0", "kycLv": "3", "acctStpMode": "cancel_maker", "feeType": "0",
        "level": "Lv1", "autoLoan": false, "enableSpotBorrow": false,
        "spotBorrowAutoRepay": false, "roleType": "0", "spotRoleType": "0", "opAuth": "1",
        "mgnIsoMode": "automatic", "ctIsoMode": "automatic", "greeksType": "PA",
        "liquidationGear": "-1"
    }]))
}

fn account_balance(state: &State, query: &HashMap<String, String>) -> Reply {
    let held = state.held_currencies();
    let ccys: Vec<String> = match query.get("ccy").filter(|v| !v.is_empty()) {
        Some(list) => {
            let wanted: Vec<&str> = list.split(',').collect();
            if wanted.len() > 20 {
                return failure(400, "51000", "Parameter ccy error");
            }
            held.into_iter()
                .filter(|c| wanted.contains(&c.as_str()))
                .collect()
        }
        None => held,
    };
    ok(json!([state.account_data(&ccys)]))
}

fn trade_fee(state: &State, query: &HashMap<String, String>, now: i64) -> Reply {
    let kind = match inst_type(query) {
        Ok(kind) => kind,
        Err(reply) => return reply,
    };
    if let Some(id) = query.get("instId").filter(|v| !v.is_empty())
        && state.instrument(id).is_none()
    {
        return failure(200, "51001", NO_SUCH_INSTRUMENT);
    }
    let (maker, taker) = (s(-state.maker_rate), s(-state.taker_rate));
    ok(json!([{
        "level": "Lv1", "instType": kind, "maker": maker, "taker": taker, "makerU": "",
        "takerU": "", "makerUSDC": maker, "takerUSDC": taker, "ruleType": "normal",
        "category": "1", "delivery": "", "exercise": "", "fiat": [], "ts": now.to_string(),
        "feeGroup": [{"groupId": "12", "maker": maker, "taker": taker, "rpiMaker": maker}]
    }]))
}

// ---- Lists -------------------------------------------------------------------------------------

struct PageArgs {
    after: Option<u64>,
    before: Option<u64>,
    limit: usize,
    begin: Option<i64>,
    end: Option<i64>,
}

fn page_args(query: &HashMap<String, String>) -> Result<PageArgs, Reply> {
    let number = |key: &str| -> Result<Option<u64>, Reply> {
        match query.get(key).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(text) => digits(text)
                .and_then(|n| u64::try_from(n).ok())
                .map(Some)
                .ok_or_else(|| failure(400, "51000", &format!("Parameter {key} error"))),
        }
    };
    let limit = match number("limit")? {
        None => 100,
        Some(0) => return Err(failure(400, "51000", "Parameter limit error")),
        Some(n) => usize::try_from(n.min(100)).unwrap_or(100),
    };
    Ok(PageArgs {
        after: number("after")?,
        before: number("before")?,
        limit,
        begin: number("begin")?.and_then(|n| i64::try_from(n).ok()),
        end: number("end")?.and_then(|n| i64::try_from(n).ok()),
    })
}

/// Newest first. `after` returns what is older than the cursor, `before` what is newer (the
/// closest ones, still newest first). Ids grow with time, so they order the rows.
fn paginate<T>(mut rows: Vec<(u64, T)>, args: &PageArgs) -> Vec<T> {
    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    if let Some(after) = args.after {
        rows.retain(|(id, _)| *id < after);
    }
    if let Some(before) = args.before {
        rows.retain(|(id, _)| *id > before);
        let skip = rows.len().saturating_sub(args.limit);
        rows.drain(..skip);
    }
    rows.into_iter()
        .take(args.limit)
        .map(|(_, row)| row)
        .collect()
}

fn listed_type(query: &HashMap<String, String>, required: bool) -> Result<bool, Reply> {
    match query.get("instType").filter(|v| !v.is_empty()) {
        None if required => Err(failure(
            400,
            "50014",
            "Parameter instType can not be empty.",
        )),
        None => Ok(true),
        Some(kind) if INST_TYPES.contains(&kind.as_str()) || kind == "ANY" => {
            Ok(kind == "SPOT" || kind == "ANY")
        }
        Some(_) => Err(failure(400, "51000", "Parameter instType error")),
    }
}

fn wanted(query: &HashMap<String, String>, key: &str, value: &str) -> bool {
    query
        .get(key)
        .filter(|v| !v.is_empty())
        .is_none_or(|list| list.split(',').any(|item| item == value))
}

fn order_filters(query: &HashMap<String, String>, order: &FakeOrder) -> bool {
    wanted(query, "ordType", &order.ord_type)
        && wanted(query, "instId", &order.inst_id)
        && wanted(query, "state", &order.state)
}

fn get_order(state: &State, query: &HashMap<String, String>) -> Reply {
    let Some(inst_id) = query.get("instId").filter(|v| !v.is_empty()) else {
        return failure(400, "50014", "Parameter instId can not be empty.");
    };
    if state.instrument(inst_id).is_none() {
        return failure(200, "51001", NO_SUCH_INSTRUMENT);
    }
    let ord_id = query.get("ordId").map_or("", String::as_str);
    let cl_ord_id = query.get("clOrdId").map_or("", String::as_str);
    if ord_id.is_empty() && cl_ord_id.is_empty() {
        return failure(200, "51003", "Either ordId or clOrdId is required");
    }
    match state
        .find_order(inst_id, ord_id, cl_ord_id)
        .map(|i| &state.orders[i])
        .filter(|o| !state.forgotten(o))
    {
        Some(order) => ok(json!([state.order_row(order, Wire::Rest, None)])),
        None => failure(200, "51603", "Order does not exist."),
    }
}

fn orders_pending(state: &State, query: &HashMap<String, String>) -> Reply {
    let (spot, args) = match (listed_type(query, false), page_args(query)) {
        (Ok(spot), Ok(args)) => (spot, args),
        (Err(reply), _) | (_, Err(reply)) => return reply,
    };
    let rows = state
        .orders
        .iter()
        .filter(|o| spot && o.active() && order_filters(query, o))
        .map(|o| (o.numeric_id(), state.order_row(o, Wire::Rest, None)))
        .collect();
    ok(Value::Array(paginate(rows, &args)))
}

fn orders_history(state: &State, query: &HashMap<String, String>, window: i64) -> Reply {
    let (spot, args) = match (listed_type(query, true), page_args(query)) {
        (Ok(spot), Ok(args)) => (spot, args),
        (Err(reply), _) | (_, Err(reply)) => return reply,
    };
    let cutoff = state.now_ms() - window;
    let rows = state
        .orders
        .iter()
        .filter(|o| spot && !o.active() && order_filters(query, o) && !state.forgotten(o))
        .filter(|o| o.c_time >= cutoff || o.u_time >= cutoff)
        .filter(|o| args.begin.is_none_or(|b| o.c_time >= b))
        .filter(|o| args.end.is_none_or(|e| o.c_time <= e))
        .map(|o| (o.numeric_id(), state.order_row(o, Wire::Rest, None)))
        .collect();
    ok(Value::Array(paginate(rows, &args)))
}

fn fills(state: &State, query: &HashMap<String, String>, window: i64, history: bool) -> Reply {
    let (spot, args) = match (listed_type(query, history), page_args(query)) {
        (Ok(spot), Ok(args)) => (spot, args),
        (Err(reply), _) | (_, Err(reply)) => return reply,
    };
    let cutoff = state.now_ms() - window;
    let rows = state
        .fills
        .iter()
        .filter(|f| spot && f.time_ms >= cutoff)
        .filter(|f| wanted(query, "instId", &f.inst_id) && wanted(query, "ordId", &f.ord_id))
        .filter(|f| args.begin.is_none_or(|b| f.time_ms >= b))
        .filter(|f| args.end.is_none_or(|e| f.time_ms <= e))
        .map(|f| (f.numeric_id(), state.fill_row(f)))
        .collect();
    ok(Value::Array(paginate(rows, &args)))
}

// ---- Orders ------------------------------------------------------------------------------------

fn text(body: &Map<String, Value>, key: &str) -> String {
    match body.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

fn required(body: &Map<String, Value>, key: &str) -> Result<String, Refusal> {
    let value = text(body, key);
    if value.is_empty() {
        Err(refuse(
            "51000",
            &format!("Parameter {key} can not be empty."),
        ))
    } else {
        Ok(value)
    }
}

fn alphanumeric(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|c| c.is_ascii_alphanumeric())
}

fn precision_error() -> Refusal {
    refuse(
        "51150",
        "The precision of the number of trades or the price exceeds the limit.",
    )
}

fn price_of(value: &str, tick: Decimal) -> Result<Decimal, Refusal> {
    let price = plain(value)
        .filter(|p| *p > Decimal::ZERO)
        .ok_or_else(|| refuse("51000", "Parameter px error"))?;
    if tick.is_zero() || (price % tick).is_zero() {
        Ok(price)
    } else {
        Err(precision_error())
    }
}

fn size_in_base(value: &str, inst: &Instrument) -> Result<Decimal, Refusal> {
    let size = plain(value)
        .filter(|p| *p > Decimal::ZERO)
        .ok_or_else(|| refuse("51000", "Parameter sz error"))?;
    if !(size % d(&inst.lot_sz)).is_zero() {
        return Err(refuse(
            "51121",
            "Order quantity must be a multiple of the lot size.",
        ));
    }
    if size < d(&inst.min_sz) {
        return Err(too_small(inst));
    }
    Ok(size)
}

fn too_small(inst: &Instrument) -> Refusal {
    refuse(
        "51020",
        &format!("Order quantity should be at least {}.", inst.min_sz),
    )
}

fn insufficient(ccy: &str) -> Refusal {
    refuse(
        "51008",
        &format!("Order failed. Insufficient {ccy} balance in account"),
    )
    .sub("1000")
}

/// What a market order will trade, after the funds are checked: the base size, and the size to
/// record on the order (shrunk to what the account holds unless `banAmend`).
struct MarketPlan {
    base: Decimal,
    recorded: Decimal,
}

fn market_plan(
    state: &State,
    inst: &Instrument,
    buy: bool,
    quote_sized: bool,
    size: Decimal,
    ban_amend: bool,
) -> Result<MarketPlan, Refusal> {
    let ticker = state
        .tickers
        .get(&inst.inst_id)
        .ok_or_else(|| refuse("51142", "No valid quotation for market orders"))?;
    let (lot, min) = (d(&inst.lot_sz), d(&inst.min_sz));
    let available_quote = state.available(&inst.quote);
    let available_base = state.available(&inst.base);
    let plan = if buy && quote_sized {
        let spend = if available_quote >= size {
            size
        } else if ban_amend || available_quote <= Decimal::ZERO {
            return Err(insufficient(&inst.quote));
        } else {
            available_quote
        };
        MarketPlan {
            base: floor_to(spend / ticker.ask, lot),
            recorded: spend,
        }
    } else if buy {
        let mut base = size;
        if base * ticker.ask > available_quote {
            if ban_amend {
                return Err(insufficient(&inst.quote));
            }
            base = floor_to(available_quote / ticker.ask, lot);
            if base < min {
                return Err(insufficient(&inst.quote));
            }
        }
        MarketPlan {
            base,
            recorded: base,
        }
    } else if quote_sized {
        let mut base = floor_to(size / ticker.bid, lot);
        if base > available_base {
            if ban_amend {
                return Err(insufficient(&inst.base));
            }
            base = floor_to(available_base, lot);
        }
        MarketPlan {
            base,
            recorded: size,
        }
    } else {
        let mut base = size;
        if base > available_base {
            if ban_amend {
                return Err(insufficient(&inst.base));
            }
            base = floor_to(available_base, lot);
            if base < min {
                return Err(insufficient(&inst.base));
            }
        }
        MarketPlan {
            base,
            recorded: base,
        }
    };
    if plan.base < min {
        return Err(too_small(inst));
    }
    Ok(plan)
}

fn place_order(state: &mut State, now: i64, body: &Map<String, Value>) -> Reply {
    let cl_ord_id = text(body, "clOrdId");
    match place_inner(state, now, body) {
        Ok(idx) => {
            let order = &state.orders[idx];
            let reply = write_reply(
                "0",
                write_row(&order.cl_ord_id, &order.ord_id, now, "0", "", ""),
            );
            if state.drop_reply_after_create {
                state.drop_reply_after_create = false;
                return Reply::Drop;
            }
            reply
        }
        Err(refusal) => write_failed(&cl_ord_id, now, &refusal),
    }
}

fn place_inner(state: &mut State, now: i64, body: &Map<String, Value>) -> Result<usize, Refusal> {
    let inst_id = required(body, "instId")?;
    let td_mode = required(body, "tdMode")?;
    let side = required(body, "side")?;
    let ord_type = required(body, "ordType")?;
    let sz_text = required(body, "sz")?;
    let inst = state
        .instrument(&inst_id)
        .cloned()
        .ok_or_else(|| refuse("51001", NO_SUCH_INSTRUMENT))?;
    if !["buy", "sell"].contains(&side.as_str()) {
        return Err(refuse("51000", "Parameter side error"));
    }
    if !["limit", "market", "post_only", "ioc", "fok"].contains(&ord_type.as_str()) {
        return Err(refuse("51000", "Parameter ordType error"));
    }
    let expected_mode = if matches!(state.acct_lv, 3 | 4) {
        "cross"
    } else {
        "cash"
    };
    if td_mode != expected_mode {
        return Err(refuse(
            "51010",
            "You can't complete this request under your current account mode.",
        ));
    }
    let cl_ord_id = text(body, "clOrdId");
    if !cl_ord_id.is_empty() {
        if !alphanumeric(&cl_ord_id, 32) {
            return Err(refuse("51000", "Parameter clOrdId error"));
        }
        if state
            .orders
            .iter()
            .any(|o| o.cl_ord_id == cl_ord_id && o.active())
        {
            return Err(refuse("51016", "Client order ID already exists"));
        }
    }
    let tag = text(body, "tag");
    if !tag.is_empty() && !alphanumeric(&tag, 16) {
        return Err(refuse("51000", "Parameter tag error"));
    }
    match (inst.state.as_str(), ord_type.as_str()) {
        ("live", _) | ("post_only", "post_only") => {}
        ("post_only", _) => {
            return Err(refuse(
                "51000",
                "Only post-only orders are accepted for this instrument",
            ));
        }
        ("preopen", _) => return Err(refuse("51021", "Instrument ID has not been listed yet")),
        _ => return Err(refuse("51022", "Instrument ID suspended")),
    }
    let market = ord_type == "market";
    let buy = side == "buy";
    let tgt_given = text(body, "tgtCcy");
    if !tgt_given.is_empty() && !["base_ccy", "quote_ccy"].contains(&tgt_given.as_str()) {
        return Err(refuse("51000", "Parameter tgtCcy error"));
    }
    let tgt_ccy = if !market {
        String::new()
    } else if tgt_given.is_empty() {
        // Spec 6.2: quote for a buy, base for a sell, unless told.
        if buy { "quote_ccy" } else { "base_ccy" }.to_owned()
    } else {
        tgt_given
    };
    let px_text = text(body, "px");
    let price = if market {
        None
    } else if px_text.is_empty() {
        return Err(refuse("51204", "Limit order price cannot be empty."));
    } else {
        Some(price_of(&px_text, d(&inst.tick_sz))?)
    };
    let quote_sized = market && tgt_ccy == "quote_ccy";
    let size = if quote_sized {
        let quote_size = plain(&sz_text)
            .filter(|v| *v > Decimal::ZERO)
            .ok_or_else(|| refuse("51000", "Parameter sz error"))?;
        if quote_size > d(&inst.max_mkt_sz) {
            return Err(refuse("51201", "Market order value exceeds the maximum."));
        }
        quote_size
    } else {
        let base_size = size_in_base(&sz_text, &inst)?;
        if !market && base_size > d(&inst.max_lmt_sz) {
            return Err(refuse(
                "51005",
                "Order amount exceeds the maximum order amount.",
            ));
        }
        base_size
    };
    let mut recorded = sz_text;
    let mut market_base = Decimal::ZERO;
    if market {
        let ban_amend = text(body, "banAmend") == "true";
        let plan = market_plan(state, &inst, buy, quote_sized, size, ban_amend)?;
        market_base = plan.base;
        recorded = s(plan.recorded);
    } else if let Some(price) = price {
        if buy && price * size > state.available(&inst.quote) {
            return Err(insufficient(&inst.quote));
        }
        if !buy && size > state.available(&inst.base) {
            return Err(insufficient(&inst.base));
        }
    }
    if state.refuse_create {
        state.refuse_create = false;
        return Err(insufficient(&inst.quote));
    }
    let ord_id = state.next_ord_id();
    state.orders.push(FakeOrder {
        ord_id,
        cl_ord_id,
        inst_id,
        side,
        ord_type: ord_type.clone(),
        td_mode,
        tgt_ccy,
        px: if market { String::new() } else { px_text },
        sz: recorded,
        state: "live".to_owned(),
        acc_fill_sz: Decimal::ZERO,
        avg_px: Decimal::ZERO,
        fee: Decimal::ZERO,
        fee_ccy: if buy {
            inst.base.clone()
        } else {
            inst.quote.clone()
        },
        c_time: now,
        u_time: now,
        cancel_source: String::new(),
        amend_source: String::new(),
        tag,
    });
    let idx = state.orders.len() - 1;
    if state.push_on_create {
        state.emit_order(idx, None, None);
    }
    match_on_create(state, idx, market_base);
    Ok(idx)
}

/// What the matching engine does with a new order right away (spec 5.4 state machine). Each
/// outcome is pushed as its own event: the trade, then the cancellation of what is left.
fn match_on_create(state: &mut State, idx: usize, market_base: Decimal) {
    let order = &state.orders[idx];
    let buy = order.side == "buy";
    let ord_type = order.ord_type.clone();
    if ord_type == "market" {
        let ticker = state.tickers[&order.inst_id];
        let price = if buy { ticker.ask } else { ticker.bid };
        let f = state.fill(idx, price, market_base, "T");
        state.orders[idx].state = "filled".to_owned();
        // Spec 5.4 rule 2: the push of a market order may carry no trade.
        let shown = (!state.market_push_without_trade).then_some(f);
        state.emit_order(idx, shown, None);
        return;
    }
    if ord_type == "limit" {
        state.cross(idx, true);
        return;
    }
    let remaining = d(&order.sz);
    let (crossing, depth, taker_px) = match state.tickers.get(&order.inst_id) {
        Some(t) => {
            let px = d(&order.px);
            if buy {
                (px >= t.ask, t.ask_sz, t.ask)
            } else {
                (px <= t.bid, t.bid_sz, t.bid)
            }
        }
        None => (false, Decimal::ZERO, Decimal::ZERO),
    };
    match ord_type.as_str() {
        // Would take liquidity: accepted, then cancelled by the engine (spec 6.2).
        "post_only" if crossing => {
            state.cancel(idx, "31");
            state.emit_order(idx, None, None);
        }
        "ioc" | "fok" => {
            let whole = ord_type == "fok";
            let source = if whole { "13" } else { "14" };
            if crossing && (!whole || depth >= remaining) {
                let f = state.fill(idx, taker_px, remaining.min(depth), "T");
                state.emit_order(idx, Some(f), None);
            }
            if state.orders[idx].active() {
                state.cancel(idx, source);
                state.emit_order(idx, None, None);
            }
        }
        _ => {}
    }
}

fn cancel_order(state: &mut State, now: i64, body: &Map<String, Value>) -> Reply {
    let cl_ord_id = text(body, "clOrdId");
    match cancel_inner(state, body) {
        Ok(idx) => {
            let order = &state.orders[idx];
            write_reply(
                "0",
                write_row(&order.cl_ord_id, &order.ord_id, now, "0", "", ""),
            )
        }
        Err(refusal) => write_failed(&cl_ord_id, now, &refusal),
    }
}

fn cancel_inner(state: &mut State, body: &Map<String, Value>) -> Result<usize, Refusal> {
    let inst_id = required(body, "instId")?;
    let (ord_id, cl_ord_id) = (text(body, "ordId"), text(body, "clOrdId"));
    if ord_id.is_empty() && cl_ord_id.is_empty() {
        return Err(refuse(
            "51407",
            "Either order ID or client order ID is required.",
        ));
    }
    let idx = state
        .find_order(&inst_id, &ord_id, &cl_ord_id)
        .filter(|i| state.orders[*i].active() && !state.cancel_refused)
        .ok_or_else(|| {
            refuse(
                "51400",
                "Order cancellation failed as the order has been filled, canceled or does not exist.",
            )
        })?;
    state.cancel(idx, "1");
    if state.push_on_cancel {
        state.emit_order(idx, None, None);
    }
    Ok(idx)
}

fn amend_order(state: &mut State, now: i64, body: &Map<String, Value>) -> Reply {
    let cl_ord_id = text(body, "clOrdId");
    let req_id = text(body, "reqId");
    match amend_inner(state, now, body) {
        Ok(idx) => {
            let order = &state.orders[idx];
            let mut row = write_row(&order.cl_ord_id, &order.ord_id, now, "0", "", "");
            row["reqId"] = json!(req_id);
            write_reply("0", row)
        }
        Err(refusal) => write_failed(&cl_ord_id, now, &refusal),
    }
}

fn amend_inner(state: &mut State, now: i64, body: &Map<String, Value>) -> Result<usize, Refusal> {
    let inst_id = required(body, "instId")?;
    let (ord_id, cl_ord_id) = (text(body, "ordId"), text(body, "clOrdId"));
    if ord_id.is_empty() && cl_ord_id.is_empty() {
        return Err(refuse("51003", "Either ordId or clOrdId is required"));
    }
    let req_id = text(body, "reqId");
    if !req_id.is_empty() && !alphanumeric(&req_id, 32) {
        return Err(refuse("51000", "Parameter reqId error"));
    }
    let (new_sz, new_px) = (text(body, "newSz"), text(body, "newPx"));
    if new_sz.is_empty() && new_px.is_empty() {
        return Err(refuse(
            "51500",
            "Either the new price or the new size is required.",
        ));
    }
    let idx = state
        .find_order(&inst_id, &ord_id, &cl_ord_id)
        .ok_or_else(|| refuse("51603", "Order does not exist."))?;
    let order = state.orders[idx].clone();
    if !order.active() {
        return Err(refuse(
            "51503",
            "Your order has already been filled or canceled.",
        ));
    }
    if order.ord_type == "market" {
        return Err(refuse(
            "51506",
            "Order modification unavailable for the order type.",
        ));
    }
    let inst = state
        .instrument(&inst_id)
        .cloned()
        .ok_or_else(|| refuse("51001", NO_SUCH_INSTRUMENT))?;
    let price = if new_px.is_empty() {
        d(&order.px)
    } else {
        price_of(&new_px, d(&inst.tick_sz))?
    };
    let size = if new_sz.is_empty() {
        d(&order.sz)
    } else {
        size_in_base(&new_sz, &inst)?
    };
    let buy = order.side == "buy";
    let crossing = state
        .tickers
        .get(&inst_id)
        .is_some_and(|t| if buy { price >= t.ask } else { price <= t.bid });
    if order.ord_type == "post_only" && crossing {
        return Err(refuse(
            "51511",
            "Amend would make the post-only order take liquidity.",
        ));
    }
    // What the order holds back now, against what it would hold.
    let held = |px: Decimal, sz: Decimal| {
        if buy {
            px * (sz - order.acc_fill_sz)
        } else {
            sz - order.acc_fill_sz
        }
    };
    let ccy = if buy { &inst.quote } else { &inst.base };
    if held(price, size) - held(d(&order.px), d(&order.sz)) > state.available(ccy) {
        return Err(refuse(
            "51502",
            "Order modification failed because of insufficient balance.",
        )
        .sub("1030"));
    }
    if let Some((code, msg)) = state.amend_fails_later.take() {
        // Accepted now, refused later: the outcome is on the stream only.
        let cancel_on_fail = text(body, "cxlOnFail") == "true";
        if cancel_on_fail {
            state.cancel(idx, "0");
        }
        let result = if cancel_on_fail { "1" } else { "-1" };
        let amend = Amend {
            req_id,
            result: result.to_owned(),
            code,
            msg,
        };
        if state.push_on_amend {
            state.emit_order(idx, None, Some(&amend));
        }
        return Ok(idx);
    }
    let order = &mut state.orders[idx];
    if !new_px.is_empty() {
        new_px.clone_into(&mut order.px);
    }
    if !new_sz.is_empty() {
        new_sz.clone_into(&mut order.sz);
    }
    order.u_time = now;
    "1".clone_into(&mut order.amend_source);
    // `newSz` is the new total: at or below what has traded, the order is done (spec 6.4).
    order.state = if order.acc_fill_sz >= size {
        "filled"
    } else if order.acc_fill_sz.is_zero() {
        "live"
    } else {
        "partially_filled"
    }
    .to_owned();
    if state.push_on_amend {
        let amend = Amend {
            req_id,
            result: "0".to_owned(),
            code: "0".to_owned(),
            msg: String::new(),
        };
        state.emit_order(idx, None, Some(&amend));
    }
    state.cross(idx, true);
    Ok(idx)
}

// ---- The REST server ---------------------------------------------------------------------------

pub struct FakeOkx {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

impl FakeOkx {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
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
    /// stream. See [`State::change_order`].
    pub fn set_order(&self, id: &str, status: &str, filled: &str) {
        self.with_state(|state| state.change_order(id, status, filled, false));
    }

    /// Moves a market's prices; resting orders they cross trade, and the stream says so.
    pub fn set_ticker(&self, inst_id: &str, ticker: Ticker) {
        self.with_state(|state| state.set_ticker(inst_id, ticker));
    }

    /// Sets a currency's balance.
    pub fn set_balance(&self, ccy: &str, amount: &str) {
        self.with_state(|state| {
            state.balances.insert(ccy.to_owned(), d(amount));
        });
    }

    pub fn posts_to_create(&self) -> usize {
        self.with_state(|s| s.order_posts)
    }

    /// How many requests to `path` arrived (any method).
    pub fn requests_to(&self, path: &str) -> usize {
        self.with_state(|s| {
            s.requests_seen
                .iter()
                .filter(|r| r.split_once(' ').is_some_and(|(_, p)| p == path))
                .count()
        })
    }
}

// ---- The private WebSocket ---------------------------------------------------------------------

/// A fake of OKX's private WebSocket: accepts connections on any path, checks the login's
/// signature, answers subscriptions, answers `ping` with `pong`, closes a connection that stays
/// silent for [`IDLE_CLOSE`] (settable), and relays what [`State`] pushes.
pub struct FakeStream {
    /// `ws://127.0.0.1:<port>/ws/v5/private`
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
    idle_ms: AtomicU64,
    frames: Mutex<Vec<String>>,
    state: Arc<Mutex<State>>,
    /// Say nothing at all (a dead feed).
    silent: AtomicBool,
    /// Refuse every subscription.
    refuse: AtomicBool,
}

impl FakeStream {
    fn start(state: Arc<Mutex<State>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("address").to_string();
        let inner = Arc::new(StreamInner {
            stop: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            idle_ms: AtomicU64::new(u64::try_from(IDLE_CLOSE.as_millis()).unwrap_or(30_000)),
            frames: Mutex::new(Vec::new()),
            state,
            silent: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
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
            url: format!("ws://{address}/ws/v5/private"),
            inner,
            thread: Some(thread),
            address,
        }
    }

    /// Every text frame clients sent, as received (`ping` included), in order.
    pub fn frames(&self) -> Vec<String> {
        self.inner.frames.lock().expect("frames").clone()
    }

    /// The frames that were JSON.
    pub fn requests(&self) -> Vec<Value> {
        self.frames()
            .iter()
            .filter_map(|f| serde_json::from_str(f).ok())
            .collect()
    }

    /// Sockets accepted so far.
    pub fn connections(&self) -> u64 {
        self.inner.connections.load(Ordering::SeqCst)
    }

    /// Sends a raw text frame to every logged-in socket (kept for the next login if none is).
    pub fn push_raw(&self, text: &str) {
        let mut state = self.inner.state.lock().expect("fake state");
        let hold = state.hold_pushes_while_unsubscribed;
        state.hub.push_raw(text, hold);
    }

    /// Closes every socket with a normal going-away close (the client should reconnect).
    pub fn drop_connections(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Closes every socket with this close code and reason.
    pub fn close_connections(&self, code: u16, reason: &str) {
        self.inner
            .state
            .lock()
            .expect("fake state")
            .hub
            .close_all(code, reason);
    }

    /// From now on answer nothing and push nothing (frames are still read and recorded).
    pub fn go_silent(&self, silent: bool) {
        self.inner.silent.store(silent, Ordering::SeqCst);
    }

    /// Answer every subscription with an error.
    pub fn refuse_subscriptions(&self, refuse: bool) {
        self.inner.refuse.store(refuse, Ordering::SeqCst);
    }

    /// How long a socket may see no frame, either way, before it is closed with 4004
    /// `No data received in 30s.` (the text is OKX's whatever the time here).
    pub fn set_idle_timeout(&self, idle: Duration) {
        self.inner.idle_ms.store(
            u64::try_from(idle.as_millis()).unwrap_or(u64::MAX),
            Ordering::SeqCst,
        );
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A login's check, in OKX's order (spec 5.1): the key first, then the timestamp (seconds), the
/// signature, the passphrase.
fn check_login(state: &State, arg: &Value) -> Result<(), (&'static str, &'static str)> {
    let field = |name: &str| arg[name].as_str().unwrap_or_default();
    let key = field("apiKey");
    if key.is_empty() {
        return Err(("60005", "Invalid apiKey"));
    }
    if key != state.api_key || state.revoked {
        return Err(("60032", "API key doesn't exist"));
    }
    let timestamp = field("timestamp");
    let Some(seconds) = digits(timestamp) else {
        return Err(("60004", "Invalid timestamp"));
    };
    if (state.now_ms() - seconds.saturating_mul(1000)).abs() > 30_000 {
        return Err(("60006", "Timestamp request expired"));
    }
    if field("sign") != sign_text(&state.secret, &format!("{timestamp}GET/users/self/verify")) {
        return Err(("60007", "Invalid sign"));
    }
    if field("passphrase") != state.passphrase {
        return Err(("60024", "Wrong passphrase"));
    }
    Ok(())
}

enum Flow {
    Continue,
    Stop,
}

struct Session<'a> {
    socket: WebSocket<TcpStream>,
    inner: &'a StreamInner,
    conn: u64,
    label: String,
    logged_in: bool,
    last_activity: Instant,
}

fn serve_socket(stream: TcpStream, inner: &StreamInner) {
    // The handshake may take a moment; once up, reads poll so the loop can push and time out.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(socket) = tungstenite::accept(stream) else {
        return;
    };
    let _ = socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(20)));
    let number = inner.connections.fetch_add(1, Ordering::SeqCst) + 1;
    let conn = inner.state.lock().expect("fake state").hub.register();
    let mut session = Session {
        socket,
        inner,
        conn,
        label: format!("{:08x}", 0x4e08_7000 + number),
        logged_in: false,
        last_activity: Instant::now(),
    };
    session.run();
    inner
        .state
        .lock()
        .expect("fake state")
        .hub
        .conns
        .remove(&conn);
}

fn timed_out(error: &tungstenite::Error) -> bool {
    matches!(
        error,
        tungstenite::Error::Io(e)
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
    )
}

impl Session<'_> {
    fn run(&mut self) {
        let generation = self.inner.generation.load(Ordering::SeqCst);
        loop {
            if self.inner.stop.load(Ordering::SeqCst)
                || self.inner.generation.load(Ordering::SeqCst) != generation
            {
                self.close(1001, "Going Away");
                return;
            }
            let idle = Duration::from_millis(self.inner.idle_ms.load(Ordering::SeqCst));
            if self.last_activity.elapsed() >= idle {
                self.close(4004, IDLE_REASON);
                return;
            }
            match self.socket.read() {
                Ok(Message::Text(frame)) => {
                    self.last_activity = Instant::now();
                    if matches!(self.handle(frame.as_str()), Flow::Stop) {
                        return;
                    }
                }
                Ok(Message::Close(_)) => return,
                Ok(_) => self.last_activity = Instant::now(),
                Err(error) if timed_out(&error) => {}
                Err(_) => return,
            }
            if !self.pump() {
                return;
            }
        }
    }

    /// Sends what was queued for this socket, and obeys a close request.
    fn pump(&mut self) -> bool {
        let (items, close) = {
            let mut state = self.inner.state.lock().expect("fake state");
            let silent = self.inner.silent.load(Ordering::SeqCst);
            let Some(conn) = state.hub.conns.get_mut(&self.conn) else {
                return false;
            };
            let items: Vec<String> = if silent {
                Vec::new()
            } else {
                conn.outbox.drain(..).collect()
            };
            (items, conn.close.take())
        };
        for item in items {
            if !self.send(&item) {
                return false;
            }
        }
        if let Some((code, reason)) = close {
            self.close(code, &reason);
            return false;
        }
        true
    }

    fn send(&mut self, text: &str) -> bool {
        self.last_activity = Instant::now();
        self.socket.send(Message::text(text)).is_ok()
    }

    fn close(&mut self, code: u16, reason: &str) {
        let frame = CloseFrame {
            code: CloseCode::from(code),
            reason: reason.into(),
        };
        let _ = self.socket.close(Some(frame));
        let _ = self.socket.flush();
        // Let the client's answer arrive before the socket is dropped.
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            match self.socket.read() {
                Err(error) if timed_out(&error) => {}
                Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    fn error(&mut self, id: Option<&Value>, code: &str, msg: &str) -> bool {
        let mut message = json!({"event": "error", "msg": msg, "code": code, "connId": self.label});
        if let Some(id) = id.filter(|id| !id.is_null()) {
            message["id"] = id.clone();
        }
        self.send(&message.to_string())
    }

    fn flow(&mut self, sent: bool) -> Flow {
        if sent { Flow::Continue } else { Flow::Stop }
    }

    fn handle(&mut self, frame: &str) -> Flow {
        self.inner
            .frames
            .lock()
            .expect("frames")
            .push(frame.to_owned());
        if self.inner.silent.load(Ordering::SeqCst) {
            return Flow::Continue;
        }
        if frame == "ping" {
            let sent = self.send("pong");
            return self.flow(sent);
        }
        let Ok(Value::Object(request)) = serde_json::from_str::<Value>(frame) else {
            let sent = self.error(None, "60012", "Illegal request: not json");
            return self.flow(sent);
        };
        let id = request.get("id").cloned();
        match request.get("op").and_then(Value::as_str) {
            Some("login") => self.login(&request, id.as_ref()),
            Some(op @ ("subscribe" | "unsubscribe")) => {
                let args = request.get("args").and_then(Value::as_array);
                self.subscribe(op, args.map_or(&[][..], |a| a.as_slice()), id.as_ref())
            }
            Some(op) => {
                let sent = self.error(id.as_ref(), "60019", &format!("Invalid op: {op}"));
                self.flow(sent)
            }
            None => {
                let sent = self.error(id.as_ref(), "60012", &format!("Invalid request: {frame}"));
                self.flow(sent)
            }
        }
    }

    fn login(&mut self, request: &Map<String, Value>, id: Option<&Value>) -> Flow {
        if self.logged_in {
            let sent = self.error(id, "60031", "Repeated login");
            return self.flow(sent);
        }
        let arg = request
            .get("args")
            .and_then(|a| a.get(0))
            .cloned()
            .unwrap_or(Value::Null);
        let verdict = check_login(&self.inner.state.lock().expect("fake state"), &arg);
        match verdict {
            Ok(()) => {
                self.logged_in = true;
                {
                    let mut state = self.inner.state.lock().expect("fake state");
                    let backlog = std::mem::take(&mut state.hub.backlog_raw);
                    if let Some(conn) = state.hub.conns.get_mut(&self.conn) {
                        conn.logged_in = true;
                        conn.outbox.extend(backlog);
                    }
                }
                let ack = json!({"event": "login", "code": "0", "msg": "", "connId": self.label});
                let sent = self.send(&ack.to_string());
                self.flow(sent)
            }
            Err((code, msg)) => {
                // The error, then the server hangs up (spec 0.3).
                self.error(id, code, msg);
                self.close(4001, "Login failed.");
                Flow::Stop
            }
        }
    }

    fn subscribe(&mut self, op: &str, args: &[Value], id: Option<&Value>) -> Flow {
        if !self.logged_in {
            let sent = self.error(id, "60011", "Please log in");
            return self.flow(sent);
        }
        if args.is_empty() {
            let sent = self.error(id, "60012", "Invalid request: args are required");
            return self.flow(sent);
        }
        for arg in args {
            let channel = arg["channel"].as_str().unwrap_or_default();
            let valid = match channel {
                "orders" => arg["instType"]
                    .as_str()
                    .is_some_and(|t| INST_TYPES.contains(&t) || t == "ANY"),
                "account" => true,
                _ => {
                    let text = format!(
                        "Wrong URL or channel:{channel},instType:{} doesn't exist. Please use the correct URL, channel and parameters referring to API document.",
                        arg["instType"].as_str().unwrap_or_default()
                    );
                    if !self.error(id, "60018", &text) {
                        return Flow::Stop;
                    }
                    continue;
                }
            };
            if !valid || self.inner.refuse.load(Ordering::SeqCst) {
                let text = format!("Invalid request: {arg}");
                if !self.error(id, "60012", &text) {
                    return Flow::Stop;
                }
                continue;
            }
            let mut ack = json!({"event": op, "arg": arg, "connId": self.label});
            if let Some(id) = id {
                ack["id"] = id.clone();
            }
            if !self.send(&ack.to_string()) {
                return Flow::Stop;
            }
            self.attach(channel, op == "subscribe");
        }
        Flow::Continue
    }

    /// Records the subscription and queues what comes with it: the account snapshot, and any push
    /// held for want of a subscriber. No snapshot of orders (spec 0.5).
    fn attach(&mut self, channel: &str, on: bool) {
        let mut state = self.inner.state.lock().expect("fake state");
        let mut queued: Vec<String> = Vec::new();
        if on && channel == "account" {
            let ccys = state.held_currencies();
            queued.push(
                json!({
                    "arg": {"channel": "account", "uid": state.uid()},
                    "eventType": "snapshot", "curPage": 1, "lastPage": true,
                    "data": [state.account_data(&ccys)]
                })
                .to_string(),
            );
            queued.append(&mut state.hub.backlog_account);
        }
        if on && channel == "orders" {
            queued.append(&mut state.hub.backlog_orders);
        }
        if let Some(conn) = state.hub.conns.get_mut(&self.conn) {
            if channel == "orders" {
                conn.orders = on;
            } else {
                conn.account = on;
            }
            conn.outbox.extend(queued);
        }
    }
}

// ---- The exchange as the conformance suite drives it -------------------------------------------

/// The fake REST API and stream together.
pub struct OkxExchange {
    pub rest: FakeOkx,
    pub stream: FakeStream,
}

impl OkxExchange {
    pub fn start() -> Self {
        let rest = FakeOkx::start();
        let stream = FakeStream::start(Arc::clone(&rest.state));
        Self { rest, stream }
    }

    /// The same, with the exchange pushing what OKX pushes by itself: the `live` event of every
    /// new order and the `canceled` event of every accepted cancel.
    pub fn start_pushing() -> Self {
        let exchange = Self::start();
        exchange.rest.with_state(|s| {
            s.push_on_create = true;
            s.push_on_cancel = true;
        });
        exchange
    }
}

impl crate::testing::conformance::Exchange for OkxExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Okx
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(uid_of(API_KEY))
    }

    fn env(&self, clock: Arc<dyn Clock>) -> crate::adapter::Env {
        self.rest
            .with_state(|s| s.client_clock = Some(Arc::clone(&clock)));
        crate::adapter::Env::default()
            .with_clock(clock)
            .with_loopback_base_url(self.rest.url())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(Duration::from_millis(5))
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
            .with_state(|s| s.orders.iter().map(|o| o.ord_id.clone()).collect())
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, announce: bool) {
        self.rest
            .with_state(|s| s.change_order(id, status, filled, announce));
    }

    fn announce_again(&self, id: &str, status: &str, filled: &str) {
        self.rest
            .with_state(|s| s.announce_again(id, status, filled));
    }

    fn cancel_will_fail_because_filled(&self) {
        // The order is already filled in the fake, so OKX's 51400 is what it says; the switch
        // makes it so for any order.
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
#[path = "fake_tests.rs"]
mod tests;
