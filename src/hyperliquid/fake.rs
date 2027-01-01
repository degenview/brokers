//! A stateful stand-in for Hyperliquid's info and exchange endpoints and its WebSocket, for tests.
//!
//! It keeps orders and trades and checks an action the way the exchange documents it: it reads the
//! JSON it was sent, puts the fields in the documented order itself, hashes them, recovers the
//! signer from the signature and looks for the account that approved it. An action whose bytes
//! differ in any way is therefore signed by a stranger, as on the real exchange. It also checks the
//! nonce, the expiry, the market's steps and the minimum value. On a perpetual it keeps a position,
//! takes reduce-only and trigger orders and changes of leverage, and can liquidate.
//!
//! The shapes of the reads follow public answers read live on 2026-12-29. What an action is answered is
//! **constructed from the reference**.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::action::Node;
use super::mapping::{Kind, dex_of};
use super::wallet::{Address, Chain, Envelope, Signature, action_hash, recover, signing_hash};
use super::{FIELD_ACCOUNT, FIELD_API_WALLET_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::model::types::PriceFigures;
use crate::secret::Credentials;
use crate::testing::loopback::LoopbackServer;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

/// The key the official SDK's tests publish. It is worth nothing.
pub const API_WALLET_KEY: &str =
    "0x0123456789012345678901234567890123456789012345678901234567890123";
/// The address of that key: the API wallet.
pub const API_WALLET: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";
/// The account that approved it.
pub const ACCOUNT: &str = "0x00000000000000000000000000000000000000aa";
/// A sub-account of that account.
pub const SUB_ACCOUNT: &str = "0x00000000000000000000000000000000000000bb";
pub const VAULT: &str = "0x00000000000000000000000000000000000000cc";
/// Another account, and an address nobody uses.
pub const STRANGER: &str = "0x00000000000000000000000000000000000000dd";
pub const NOBODY: &str = "0x00000000000000000000000000000000000000ee";

/// UBTC/USDC, by the number it has on the real network.
pub const MARKET: &str = "@142";
const MARKET_NUMBER: u64 = 10_142;
const PRICE: &str = "90000";
const FIRST_ORDER: u64 = 645_329_000_000;

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_ACCOUNT, ACCOUNT)
        .with(FIELD_API_WALLET_KEY, API_WALLET_KEY)
}

fn now_ms() -> i64 {
    SystemClock.now_ms()
}

/// The asset a spot market of the fake trades.
fn base_of(coin: &str) -> &'static str {
    match coin {
        MARKET => "UBTC",
        "@107" => "HYPE",
        _ => "PURR",
    }
}

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap_or_default()
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: u64,
    pub coin: String,
    pub cloid: Option<String>,
    pub buy: bool,
    pub price: Decimal,
    pub size: Decimal,
    pub filled: Decimal,
    pub tif: String,
    pub status: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub reduce_only: bool,
    /// The trigger price and `tp` or `sl`, for an order that waits for it.
    pub trigger: Option<(Decimal, String)>,
}

impl FakeOrder {
    /// The order as the stream writes it.
    fn basic(&self) -> Value {
        json!({
            "coin": self.coin, "side": if self.buy { "B" } else { "A" },
            "limitPx": self.price.to_string(), "sz": (self.size - self.filled).to_string(),
            "oid": self.id, "timestamp": self.created_ms, "origSz": self.size.to_string(),
            "cloid": self.cloid
        })
    }

    /// The order as the info endpoint writes it.
    fn full(&self) -> Value {
        let mut row = self.basic();
        let (kind, condition, price) = match &self.trigger {
            Some((price, role)) => {
                let above = (role == "sl") == self.buy;
                (
                    if role == "sl" {
                        "Stop Market"
                    } else {
                        "Take Profit Market"
                    },
                    format!("Price {} {price}", if above { "above" } else { "below" }),
                    price.to_string(),
                )
            }
            None if self.tif == "LiquidationMarket" => ("Market", "N/A".into(), "0.0".into()),
            None => ("Limit", "N/A".into(), "0.0".into()),
        };
        for (name, value) in [
            ("triggerCondition", json!(condition)),
            ("isTrigger", json!(self.trigger.is_some())),
            ("triggerPx", json!(price)),
            ("children", json!([])),
            ("isPositionTpsl", json!(false)),
            ("reduceOnly", json!(self.reduce_only)),
            ("orderType", json!(kind)),
            (
                "tif",
                if self.trigger.is_some() {
                    Value::Null
                } else {
                    json!(self.tif)
                },
            ),
        ] {
            row[name] = value;
        }
        row
    }

    /// The order and its state as the stream tells them.
    pub(super) fn told(&self) -> Value {
        self.state(self.basic())
    }

    fn state(&self, order: Value) -> Value {
        json!({"order": order, "status": self.status, "statusTimestamp": self.updated_ms})
    }
}

/// A position on a perpetual: its size (negative for a short) and entry price.
#[derive(Clone, Copy, Debug)]
pub struct FakePosition {
    pub size: Decimal,
    pub entry: Decimal,
}

/// A market orders can be sent to.
struct FakeMarket {
    name: &'static str,
    /// Its number on the real network, and on the test network, where the list of perpetuals is
    /// another one.
    number: Option<u64>,
    testnet: Option<u64>,
    size_decimals: u32,
    max_leverage: u32,
}

/// `BTC`'s number on the test network.
pub const TESTNET_BTC: u64 = 3;

const fn spot(name: &'static str, number: u64, size_decimals: u32) -> FakeMarket {
    FakeMarket {
        name,
        number: Some(number),
        testnet: Some(number),
        size_decimals,
        max_leverage: 1,
    }
}

const fn future(
    name: &'static str,
    (number, testnet): (Option<u64>, Option<u64>),
    size_decimals: u32,
    max_leverage: u32,
) -> FakeMarket {
    FakeMarket {
        name,
        number,
        testnet,
        size_decimals,
        max_leverage,
    }
}

const MARKETS: [FakeMarket; 7] = [
    spot(MARKET, MARKET_NUMBER, 5),
    spot("@107", 10_107, 2),
    spot("PURR/USDC", 10_000, 0),
    future("BTC", (Some(0), Some(TESTNET_BTC)), 5, 40),
    future("ETH", (Some(1), Some(4)), 4, 25),
    future("SOL", (Some(3), Some(0)), 2, 10),
    future("xyz:TSLA", (Some(110_000), None), 3, 20),
];

impl FakeMarket {
    fn named(name: &str) -> Option<&'static Self> {
        MARKETS.iter().find(|m| m.name == name)
    }

    fn is_perp(&self) -> bool {
        Kind::Perp.owns(self.name)
    }

    /// The step of a price here, by the exchange's rule: five digits, and fewer decimals the more
    /// a size may have.
    fn step_at(&self, price: Decimal) -> Decimal {
        let most = if self.is_perp() { 6 } else { 8 };
        PriceFigures {
            digits: 5,
            finest: Decimal::new(1, most - self.size_decimals),
        }
        .step_at(price)
    }
}

fn market_of(state: &State, number: Option<u64>) -> Option<&'static FakeMarket> {
    let number = Some(number?);
    MARKETS
        .iter()
        .find(|m| number == if state.testnet { m.testnet } else { m.number })
}

/// Where the REST fake announces what it changes: the fake stream's queue.
pub struct PushSink(Arc<StreamInner>);

#[derive(Default)]
pub struct State {
    pub orders: Vec<FakeOrder>,
    /// Trades as the info endpoint lists them, oldest first.
    pub fills: Vec<Value>,
    /// Rows added to the lists of open and past orders as they are (perpetuals, odd shapes), by
    /// the name of their exchange.
    pub extra_orders: HashMap<String, Vec<Value>>,
    /// The `clearinghouseState` of each perpetuals exchange, where it is not empty.
    pub perp_states: HashMap<String, Value>,
    /// `userAbstraction`. With `unifiedAccount` the money behind the positions is the USDC of
    /// [`Self::wallet`], and the exchanges' own states say nothing of it.
    pub mode: Option<String>,
    /// The bids and asks of [`MARKET`], best first; `None` for the usual ones.
    pub book: Option<[Vec<(String, String)>; 2]>,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Drop the connection of the next action without carrying it out.
    pub drop_next_action: bool,
    /// Answer the next action with this HTTP status, carrying out nothing.
    pub fail_next_action: Option<u16>,
    /// Refuse the next order as an account without the funds would be.
    pub refuse_create: bool,
    /// Answer the next order with this `response` and create nothing.
    pub answer_create: Option<Value>,
    /// Answer the next N requests with HTTP 429.
    pub rate_limit_next: usize,
    /// The API wallet was removed.
    pub revoked: bool,
    /// When the API wallet's approval ends.
    pub key_ends_ms: Option<i64>,
    /// Find no order by its client id, as a lagging lookup would.
    pub miss_client_lookup: bool,
    /// Refuse every cancel as if the order were gone.
    pub cancel_refused: bool,
    /// Announce each order the actions create or cancel, and each trade, on the fake stream.
    pub push_sink: Option<PushSink>,
    /// The clock of the program under test. The exchange's time passes with it, and is not moved
    /// when somebody sets it.
    clock: Option<(Arc<dyn Clock>, i64, i64)>,
    /// When asked for this, let so much time pass before answering.
    pub slow_answer: Option<(String, Arc<crate::testing::ManualClock>, i64)>,
    /// How far the exchange's clock is ahead of this computer's.
    pub clock_skew_ms: i64,
    /// Answer these requests of the info endpoint with this instead.
    pub answers: HashMap<String, (u16, Value)>,
    /// Which network the fake is: actions signed for the other are refused.
    pub testnet: bool,
    /// Take actions signed for either network, each with that network's own market numbers.
    pub any_network: bool,
    /// What each market trades at, where it can move. The book is then made around it.
    pub prices: HashMap<String, Decimal>,
    /// The spot balances, where trades change them; `None` for the usual ones, which stay.
    pub wallet: Option<HashMap<String, Decimal>>,
    /// Carry out the next action, then drop the connection without replying.
    pub drop_next_reply: bool,
    /// The positions on perpetuals, by market.
    pub positions: HashMap<String, FakePosition>,
    /// Leverage by market, where it is not cross 20x: whether cross, and how much.
    pub leverage: HashMap<String, (bool, u32)>,
    /// These markets allow isolated margin only.
    pub isolated_only: HashSet<String>,
    /// The money behind the positions; `None` for 10,000.
    pub equity: Option<Decimal>,
    /// The position is closed elsewhere just as the next order arrives.
    pub close_before_next_order: bool,
    /// Change the leverage, then drop the connection without replying.
    pub drop_reply_after_leverage: bool,
    /// After the next action, answer this request of the info endpoint with a fault.
    pub fail_after_action: Option<String>,
    /// Refuse the next change of leverage with this text.
    pub refuse_leverage: Option<String>,
    nonces: HashSet<u64>,
    /// Every request: the `type` it asked for, on `info` or `exchange`.
    pub requests_seen: Vec<String>,
    /// Every action received, as the JSON of the whole request.
    pub actions: Vec<Value>,
}

impl State {
    fn follow(&mut self, clock: Arc<dyn Clock>) {
        let uptime = clock.uptime_ms();
        self.clock = Some((clock, uptime, now_ms()));
    }

    /// The exchange's time.
    pub fn server_now(&self) -> i64 {
        let passed = match &self.clock {
            Some((clock, uptime, then)) => then + clock.uptime_ms() - uptime,
            None => now_ms(),
        };
        passed + self.clock_skew_ms
    }

    fn wallet_error(address: &str) -> Reply {
        err(&format!("User or API Wallet {address} does not exist."))
    }

    pub(super) fn announce(&self, channel: &str, data: &Value) {
        if let Some(sink) = &self.push_sink {
            push(&sink.0, channel, data);
        }
    }

    pub fn price_of(&self, coin: &str) -> Decimal {
        self.prices
            .get(coin)
            .copied()
            .unwrap_or_else(|| decimal(PRICE))
    }

    /// The valid price nearest below `price`.
    pub(super) fn on_step(&self, coin: &str, price: Decimal) -> Decimal {
        FakeMarket::named(coin).map_or(price, |market| {
            let step = market.step_at(price);
            ((price / step).floor() * step).normalize()
        })
    }

    pub(super) fn max_leverage(coin: &str) -> u32 {
        FakeMarket::named(coin).map_or(20, |market| market.max_leverage)
    }

    /// The book of a market: two levels a step and five steps from its price, worth some 5,000 and
    /// 50,000. Where prices do not move, the usual one.
    fn book_of(&self, coin: &str) -> [Vec<(String, String)>; 2] {
        let (Some(price), Some(market)) = (self.prices.get(coin), FakeMarket::named(coin)) else {
            return self.sides();
        };
        let level = |steps: i64, value: i64| {
            let at = price + market.step_at(*price) * Decimal::from(steps);
            let at = self.on_step(coin, at);
            let size = (Decimal::from(value) / at).round_dp(market.size_decimals);
            (at.to_string(), size.to_string())
        };
        [
            vec![level(-1, 5_000), level(-5, 50_000)],
            vec![level(1, 5_000), level(5, 50_000)],
        ]
    }

    /// Whether the account keeps one balance for spot and perpetuals.
    fn is_unified(&self) -> bool {
        self.mode.as_deref() == Some("unifiedAccount") && self.wallet.is_some()
    }

    /// The margin the positions take, at the mark price.
    fn margin_used(&self) -> Decimal {
        self.positions
            .iter()
            .map(|(coin, position)| {
                let value = position.size.abs() * self.price_of(coin);
                (value / Decimal::from(self.leverage_of(coin).1)).round_dp(6)
            })
            .sum()
    }

    /// What of an asset is held: by resting spot orders and, where there is one balance for all, by
    /// the positions. That is how the holds of such accounts were seen to add up.
    fn held(&self, asset: &str) -> Decimal {
        let margin = if self.is_unified() && asset == "USDC" {
            self.margin_used()
        } else {
            Decimal::ZERO
        };
        let resting: Decimal = self
            .orders
            .iter()
            .filter(|o| o.status == "open" && Kind::Spot.owns(&o.coin))
            .filter_map(|o| {
                let left = o.size - o.filled;
                match (o.buy, base_of(&o.coin)) {
                    (true, _) if asset == "USDC" => Some(left * o.price),
                    (false, base) if asset == base => Some(left),
                    _ => None,
                }
            })
            .sum();
        resting + margin
    }

    /// Moves the money of a trade, where there is any. Answers the profit it realized, the fee and
    /// the asset the fee is in.
    fn settle(
        &mut self,
        order: &FakeOrder,
        size: Decimal,
        price: Decimal,
    ) -> (Decimal, Decimal, &'static str) {
        let value = size * price;
        if Kind::Perp.owns(&order.coin) {
            let fee = (value * decimal("0.00045")).round_dp(6);
            let realized = match self.positions.get(&order.coin) {
                Some(held) if (held.size > Decimal::ZERO) != order.buy => {
                    let closed = size.min(held.size.abs());
                    let gain = closed * (price - held.entry);
                    if order.buy { -gain } else { gain }
                }
                _ => Decimal::ZERO,
            };
            let is_unified = self.is_unified();
            match &mut self.wallet {
                Some(wallet) if is_unified => {
                    *wallet.entry("USDC".to_owned()).or_default() += realized - fee;
                }
                Some(_) => {
                    if let Some(equity) = &mut self.equity {
                        *equity += realized - fee;
                    }
                }
                None => {}
            }
            return (realized, fee, "USDC");
        }
        let base = base_of(&order.coin);
        let rate = decimal("0.0007");
        let (fee, token) = if order.buy {
            ((size * rate).round_dp(8), base)
        } else {
            ((value * rate).round_dp(8), "USDC")
        };
        if let Some(wallet) = &mut self.wallet {
            let sign = if order.buy {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            *wallet.entry(base.to_owned()).or_default() += size * sign;
            *wallet.entry("USDC".to_owned()).or_default() -= value * sign;
            *wallet.entry(token.to_owned()).or_default() -= fee;
        }
        (Decimal::ZERO, fee, token)
    }

    /// Adds an order that this account placed somewhere else.
    pub(super) fn add_foreign_order(
        &mut self,
        coin: &str,
        buy: bool,
        size: Decimal,
        price: Decimal,
    ) -> usize {
        self.orders.push(FakeOrder {
            id: FIRST_ORDER + self.orders.len() as u64,
            coin: coin.to_owned(),
            cloid: None,
            buy,
            price,
            size,
            filled: Decimal::ZERO,
            tif: "FrontendMarket".to_owned(),
            status: "open".to_owned(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
            reduce_only: false,
            trigger: None,
        });
        self.orders.len() - 1
    }

    fn sides(&self) -> [Vec<(String, String)>; 2] {
        let level = |price: &str, size: &str| (price.to_owned(), size.to_owned());
        self.book.clone().unwrap_or_else(|| {
            [
                vec![level("89999", "0.5"), level("89990", "2")],
                vec![level("90010", "0.4"), level("90020", "3")],
            ]
        })
    }

    pub fn leverage_of(&self, coin: &str) -> (bool, u32) {
        let usual = (
            !self.isolated_only.contains(coin),
            State::max_leverage(coin).min(20),
        );
        self.leverage.get(coin).copied().unwrap_or(usual)
    }

    /// The largest order the margin allows in a market.
    fn max_order(&self, coin: &str) -> Decimal {
        let equity = match &self.wallet {
            Some(wallet) if self.is_unified() => {
                let owned = wallet.get("USDC").copied().unwrap_or_default();
                (owned - self.held("USDC")).max(Decimal::ZERO)
            }
            _ => self.equity.unwrap_or(decimal("10000")),
        };
        (equity * Decimal::from(self.leverage_of(coin).1) / self.price_of(coin)).round_dp(5)
    }

    /// Reduce only orders are cancelled when there is nothing (more) they could reduce.
    fn end_orders_without_position(&mut self, coin: &str) {
        let held = self.positions.get(coin).map_or(Decimal::ZERO, |p| p.size);
        for order in &mut self.orders {
            let reduces = !held.is_zero() && (held > Decimal::ZERO) != order.buy;
            if order.coin == coin && order.status == "open" && order.reduce_only && !reduces {
                order.status = "reduceOnlyCanceled".to_owned();
                order.updated_ms = now_ms();
            }
        }
    }

    /// The market reaches the price of an order: it trades in full, if it still waits.
    pub fn reach(&mut self, id: &str) {
        let index = position(self, id);
        let order = self.orders[index].clone();
        if order.status == "open" {
            let price = order.trigger.map_or(order.price, |(price, _)| price);
            self.trade(index, order.size - order.filled, price, false);
        }
    }

    /// Moves a position by a trade and says what the trade did, in Hyperliquid's words.
    fn move_position(&mut self, coin: &str, buy: bool, size: Decimal, price: Decimal) -> String {
        let signed = if buy { size } else { -size };
        let before = self.positions.get(coin).copied();
        let was = before.map_or(Decimal::ZERO, |p| p.size);
        let now = was + signed;
        let grows = was.is_zero() || (was > Decimal::ZERO) == buy;
        if now.is_zero() {
            self.positions.remove(coin);
        } else {
            let entry = match before {
                Some(p) if (p.size > Decimal::ZERO) == (now > Decimal::ZERO) => p.entry,
                _ => price,
            };
            self.positions
                .insert(coin.to_owned(), FakePosition { size: now, entry });
        }
        match (grows, buy) {
            (true, true) => "Open Long",
            (true, false) => "Open Short",
            (false, true) => "Close Short",
            (false, false) => "Close Long",
        }
        .to_owned()
    }

    /// Trades `size` more of an order at `price`.
    pub(super) fn trade(&mut self, index: usize, size: Decimal, price: Decimal, taker: bool) {
        let order = &mut self.orders[index];
        order.filled += size;
        order.updated_ms = now_ms();
        if order.filled >= order.size {
            order.status = "filled".to_owned();
        }
        let order = order.clone();
        let (realized, fee, fee_token) = if self.prices.is_empty() {
            (Decimal::ZERO, size * price * decimal("0.0007"), "USDC")
        } else {
            self.settle(&order, size, price)
        };
        let dir = if Kind::Perp.owns(&order.coin) {
            let dir = self.move_position(&order.coin, order.buy, size, price);
            self.end_orders_without_position(&order.coin);
            dir
        } else if order.buy {
            "Buy".to_owned()
        } else {
            "Sell".to_owned()
        };
        let fill = json!({
            "coin": order.coin, "px": price.to_string(), "sz": size.to_string(),
            "side": if order.buy { "B" } else { "A" }, "time": now_ms(),
            "startPosition": "0.0", "dir": dir,
            "closedPnl": realized.to_string(), "hash": format!("0x{:064x}", 1), "oid": order.id,
            "crossed": taker, "fee": fee.normalize().to_string(),
            "tid": self.fills.len() + 1, "feeToken": fee_token, "cloid": order.cloid, "twapId": null
        });
        self.fills.push(fill);
    }

    /// Closes the whole position in `coin` as a liquidation: cancels its orders, trades at `price`
    /// in two parts with an order of the exchange's own, and announces all of it.
    pub fn liquidate(&mut self, coin: &str, price: &str) {
        let Some(position) = self.positions.get(coin).copied() else {
            return;
        };
        let mut news = Vec::new();
        for order in &mut self.orders {
            if order.coin == coin && order.status == "open" {
                order.status = "liquidatedCanceled".to_owned();
                order.updated_ms = now_ms();
                news.push(order.state(order.basic()));
            }
        }
        let first_fill = self.fills.len();
        let size = position.size.abs();
        self.orders.push(FakeOrder {
            id: FIRST_ORDER + self.orders.len() as u64,
            coin: coin.to_owned(),
            cloid: None,
            buy: position.size < Decimal::ZERO,
            price: decimal(price),
            size,
            filled: Decimal::ZERO,
            tif: "LiquidationMarket".to_owned(),
            status: "open".to_owned(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
            reduce_only: true,
            trigger: None,
        });
        let index = self.orders.len() - 1;
        let half = (size / Decimal::TWO).round_dp(5);
        self.trade(index, half, decimal(price), true);
        self.trade(index, size - half, decimal(price), true);
        let dir = format!(
            "Liquidated {} {}",
            if self.leverage_of(coin).0 {
                "Cross"
            } else {
                "Isolated"
            },
            if position.size > Decimal::ZERO {
                "Long"
            } else {
                "Short"
            }
        );
        for fill in &mut self.fills[first_fill..] {
            fill["dir"] = json!(dir);
            fill["liquidation"] =
                json!({"liquidatedUser": ACCOUNT, "markPx": price, "method": "market"});
        }
        let order = &self.orders[index];
        news.push(order.state(order.basic()));
        self.announce("orderUpdates", &json!(news));
        let fills = self.fills[first_fill..].to_vec();
        self.announce("userFills", &json!({"user": ACCOUNT, "fills": fills}));
    }

    /// `clearinghouseState`'s rows for the positions held here on one exchange.
    fn position_rows(&self, dex: &str) -> Vec<Value> {
        let mut rows: Vec<Value> = Vec::new();
        for (coin, position) in self
            .positions
            .iter()
            .filter(|(coin, _)| dex_of(coin) == dex)
        {
            let mark = self.price_of(coin);
            let value = position.size.abs() * mark;
            let gain = position.size * (mark - position.entry);
            let (cross, leverage) = self.leverage_of(coin);
            rows.push(json!({"type": "oneWay", "position": {
                "coin": coin, "szi": position.size.to_string(),
                "leverage": {"type": if cross { "cross" } else { "isolated" }, "value": leverage},
                "entryPx": position.entry.to_string(), "positionValue": value.to_string(),
                "unrealizedPnl": gain.to_string(), "liquidationPx": null,
                "marginUsed": (value / Decimal::from(leverage)).round_dp(6).to_string(),
                "maxLeverage": State::max_leverage(coin)}}));
        }
        rows
    }
}

pub struct FakeHyperliquid {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn ok(kind: &str, statuses: &Value) -> Reply {
    Reply::json(
        200,
        json!({"status": "ok", "response": {"type": kind, "data": {"statuses": statuses}}})
            .to_string(),
    )
}

fn err(text: &str) -> Reply {
    Reply::json(200, json!({"status": "err", "response": text}).to_string())
}

fn unparsable() -> Reply {
    Reply::Respond {
        status: 422,
        headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
        body: "Failed to deserialize the JSON body into the target type".to_owned(),
        delay: None,
    }
}

/// The names and order of an action's fields, as the reference gives them. `None` for a shape it
/// does not have.
fn canonical(action: &Value) -> Option<Node> {
    let text = |value: &Value| value.as_str().map(Node::text);
    let number = |value: &Value| value.as_u64().map(Node::Number);
    let flag = |value: &Value| value.as_bool().map(Node::Flag);
    let list = |value: &Value, item: &dyn Fn(&Value) -> Option<Node>| {
        Some(Node::List(
            value.as_array()?.iter().map(item).collect::<Option<_>>()?,
        ))
    };
    match action["type"].as_str()? {
        "order" => Some(Node::Map(vec![
            ("type", Node::text("order")),
            (
                "orders",
                list(&action["orders"], &|order| {
                    let mut fields = vec![
                        ("a", number(&order["a"])?),
                        ("b", flag(&order["b"])?),
                        ("p", text(&order["p"])?),
                        ("s", text(&order["s"])?),
                        ("r", flag(&order["r"])?),
                        (
                            "t",
                            Node::Map(vec![match order["t"].get("trigger") {
                                Some(trigger) => (
                                    "trigger",
                                    Node::Map(vec![
                                        ("isMarket", flag(&trigger["isMarket"])?),
                                        ("triggerPx", text(&trigger["triggerPx"])?),
                                        ("tpsl", text(&trigger["tpsl"])?),
                                    ]),
                                ),
                                None => (
                                    "limit",
                                    Node::Map(vec![("tif", text(&order["t"]["limit"]["tif"])?)]),
                                ),
                            }]),
                        ),
                    ];
                    if let Some(cloid) = order.get("c") {
                        fields.push(("c", text(cloid)?));
                    }
                    Some(Node::Map(fields))
                })?,
            ),
            ("grouping", text(&action["grouping"])?),
        ])),
        "updateLeverage" => Some(Node::Map(vec![
            ("type", Node::text("updateLeverage")),
            ("asset", number(&action["asset"])?),
            ("isCross", flag(&action["isCross"])?),
            ("leverage", number(&action["leverage"])?),
        ])),
        "cancel" => Some(Node::Map(vec![
            ("type", Node::text("cancel")),
            (
                "cancels",
                list(&action["cancels"], &|cancel| {
                    Some(Node::Map(vec![
                        ("a", number(&cancel["a"])?),
                        ("o", number(&cancel["o"])?),
                    ]))
                })?,
            ),
        ])),
        _ => None,
    }
}

impl FakeHyperliquid {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            serve(&mut state, request)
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
            let index = position(state, id);
            let more = decimal(filled) - state.orders[index].filled;
            if more > Decimal::ZERO {
                let price = state.orders[index].price;
                state.trade(index, more, price, false);
            }
            state.orders[index].status = own_status(status).to_owned();
            state.orders[index].updated_ms = now_ms();
        });
    }

    /// How often the info endpoint was asked for `kind`, or the exchange endpoint to do it.
    pub fn count(&self, kind: &str) -> usize {
        self.with_state(|s| s.requests_seen.iter().filter(|seen| *seen == kind).count())
    }
}

fn position(state: &State, id: &str) -> usize {
    state
        .orders
        .iter()
        .position(|o| o.id.to_string() == id)
        .expect("a known order")
}

/// What a conformance scenario calls a status, in Hyperliquid's words.
fn own_status(status: &str) -> &'static str {
    match status {
        "FILLED" => "filled",
        "CANCELLED" => "canceled",
        _ => "open",
    }
}

fn serve(state: &mut State, request: &RecordedRequest) -> Reply {
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let exchange = request.path() == "/exchange";
    let kind = if exchange {
        &body["action"]["type"]
    } else {
        &body["type"]
    };
    let kind = kind.as_str().unwrap_or_default().to_owned();
    state.requests_seen.push(kind.clone());
    if let Some((slow, clock, ms)) = &state.slow_answer
        && *slow == kind
    {
        clock.advance(*ms);
    }
    if state.rate_limit_next > 0 {
        state.rate_limit_next -= 1;
        return Reply::json(429, "null");
    }
    if request.method != "POST" {
        return unparsable();
    }
    if exchange {
        return act(state, &body);
    }
    if let Some((status, answer)) = state.answers.get(&kind) {
        return Reply::json(*status, answer.to_string());
    }
    match info(state, &kind, &body) {
        Some(answer) => Reply::json(200, answer.to_string()),
        None => unparsable(),
    }
}

fn token(name: &str, index: u64, decimals: u32) -> Value {
    json!({"name": name, "szDecimals": decimals, "weiDecimals": 8, "index": index,
        "tokenId": format!("0x{index:032x}"), "isCanonical": index < 2, "evmContract": null,
        "fullName": null})
}

fn spot_meta() -> Value {
    json!({
        "tokens": [token("USDC", 0, 8), token("PURR", 1, 0), token("HYPE", 150, 2),
            token("UBTC", 197, 5), token("USDH", 360, 2)],
        // Not in the order of their numbers, and with numbers missing, as on the real network.
        "universe": [
            {"tokens": [1, 0], "name": "PURR/USDC", "index": 0, "isCanonical": true},
            {"tokens": [197, 0], "name": MARKET, "index": 142, "isCanonical": false},
            {"tokens": [150, 0], "name": "@107", "index": 107, "isCanonical": false},
            {"tokens": [999, 0], "name": "@998", "index": 998, "isCanonical": false}
        ]
    })
}

/// The prices of the pairs, among those of markets that are none (`#10`) and in another order.
fn spot_contexts(prices: &HashMap<String, Decimal>) -> Value {
    let mut rows = json!([
        {"coin": "PURR/USDC", "midPx": "0.070498", "markPx": "0.070531", "prevDayPx": "0.07"},
        {"coin": "#10", "midPx": "0.5", "markPx": "0.5", "prevDayPx": "0.5"},
        {"coin": "@107", "midPx": "63.6115", "markPx": "63.592", "prevDayPx": "68.2"},
        {"coin": MARKET, "midPx": null, "markPx": "90000.5", "prevDayPx": "91000"}
    ]);
    for row in rows.as_array_mut().into_iter().flatten() {
        if let Some(price) = row["coin"].as_str().and_then(|coin| prices.get(coin)) {
            row["midPx"] = json!(price.to_string());
            row["markPx"] = json!(price.to_string());
        }
    }
    rows
}

fn perp(name: &str, decimals: u32, leverage: u32, isolated: &HashSet<String>) -> Value {
    let mut row = json!({"name": name, "szDecimals": decimals, "maxLeverage": leverage});
    if isolated.contains(name) {
        row["onlyIsolated"] = json!(true);
        row["marginMode"] = json!("strictIsolated");
    }
    row
}

/// The test network's own list: other markets first, so every number is another.
fn testnet_meta(isolated: &HashSet<String>) -> Value {
    json!({"universe": [perp("SOL", 2, 10, isolated), perp("APT", 2, 5, isolated),
        perp("ATOM", 2, 5, isolated), perp("BTC", 5, 40, isolated), perp("ETH", 4, 25, isolated)],
        "marginTables": [], "collateralToken": 0})
}

fn perp_metas(isolated: &HashSet<String>) -> Value {
    json!([
        {"universe": [
            perp("BTC", 5, 40, isolated),
            perp("ETH", 4, 25, isolated),
            {"name": "LOOM", "szDecimals": 1, "maxLeverage": 3, "isDelisted": true},
            perp("SOL", 2, 10, isolated)
        ], "marginTables": [], "collateralToken": 0},
        {"universe": [perp("xyz:TSLA", 3, 20, isolated)],
            "marginTables": [], "collateralToken": 0},
        {"universe": [{"name": "flx:GOLD", "szDecimals": 3, "maxLeverage": 20}],
            "marginTables": [], "collateralToken": 360}
    ])
}

fn role(state: &State, address: &str) -> Value {
    match address {
        ACCOUNT | STRANGER => json!({"role": "user"}),
        SUB_ACCOUNT => json!({"role": "subAccount", "data": {"master": ACCOUNT}}),
        VAULT => json!({"role": "vault"}),
        API_WALLET if !state.revoked => json!({"role": "agent", "data": {"user": ACCOUNT}}),
        _ => json!({"role": "missing"}),
    }
}

fn info(state: &State, kind: &str, body: &Value) -> Option<Value> {
    let user = body["user"].as_str().unwrap_or_default();
    // Every account but the two that trade is empty, as a wrong address would be.
    let ours = user == ACCOUNT || user == SUB_ACCOUNT;
    let dex = body["dex"].as_str().unwrap_or_default();
    let extra = |dex: &str| state.extra_orders.get(dex).cloned().unwrap_or_default();
    Some(match kind {
        "userRole" => role(state, user),
        "extraAgents" => match state.key_ends_ms {
            Some(end) if user == ACCOUNT => {
                json!([{"name": "degenview", "address": API_WALLET, "validUntil": end}])
            }
            _ => json!([]),
        },
        "spotMeta" => spot_meta(),
        "spotMetaAndAssetCtxs" => json!([spot_meta(), spot_contexts(&state.prices)]),
        "allPerpMetas" => perp_metas(&state.isolated_only),
        "meta" if state.testnet || state.any_network => testnet_meta(&state.isolated_only),
        "meta" => perp_metas(&state.isolated_only)[0].clone(),
        "perpDexs" => json!([null, {"name": "xyz", "fullName": "XYZ"}, {"name": "flx"}]),
        "activeAssetData" => {
            let coin = body["coin"].as_str()?;
            let (cross, leverage) = state.leverage_of(coin);
            let most = state.max_order(coin);
            let other = if state.is_unified() {
                most + state
                    .positions
                    .get(coin)
                    .map_or(Decimal::ZERO, |p| p.size.abs())
            } else {
                most + decimal("0.1")
            };
            json!({"user": user, "coin": coin,
                "leverage": {"type": if cross { "cross" } else { "isolated" }, "value": leverage},
                "maxTradeSzs": [most.to_string(), other.to_string()],
                "availableToTrade": ["10000.0", "10000.0"],
                "markPx": state.price_of(coin).to_string()})
        }
        "userAbstraction" => json!(state.mode.as_deref().unwrap_or("default")),
        "userFees" => json!({"userCrossRate": "0.00045", "userAddRate": "0.00015",
            "userSpotCrossRate": "0.0007", "userSpotAddRate": "0.0004"}),
        "clearinghouseState" => {
            let mut answer = state.perp_states.get(dex).cloned().unwrap_or_else(|| {
                json!({"marginSummary": {"accountValue": "0.0", "totalNtlPos": "0.0",
                    "totalRawUsd": "0.0", "totalMarginUsed": "0.0"}, "assetPositions": []})
            });
            let rows = if ours {
                state.position_rows(dex)
            } else {
                Vec::new()
            };
            if ours && dex.is_empty() && state.wallet.is_some() {
                let total = |field: &str| -> Decimal {
                    rows.iter()
                        .filter_map(|row| row["position"][field].as_str())
                        .map(decimal)
                        .sum()
                };
                // With one balance for all, only the margin of what is open shows here.
                let equity = if state.is_unified() {
                    total("marginUsed")
                } else {
                    state.equity.unwrap_or_default() + total("unrealizedPnl")
                };
                answer["marginSummary"]["accountValue"] = json!(equity.to_string());
                let used = total("marginUsed");
                answer["marginSummary"]["totalMarginUsed"] = json!(used.to_string());
                // "transfer_margin_required = max(initial_margin_required, 0.1 * total_position_value)"
                let kept = used.max(total("positionValue") * decimal("0.1"));
                answer["withdrawable"] = json!((equity - kept).max(Decimal::ZERO).to_string());
            }
            if let Some(held) = answer["assetPositions"].as_array_mut() {
                held.extend(rows);
            }
            answer["time"] = json!(state.server_now());
            answer
        }
        "spotClearinghouseState" if ours && state.wallet.is_some() => {
            let rows: Vec<Value> = state
                .wallet
                .iter()
                .flatten()
                .map(|(asset, total)| {
                    json!({"coin": asset, "token": 0, "total": total.to_string(),
                        "hold": state.held(asset).to_string(), "entryNtl": "0.0"})
                })
                .collect();
            json!({"balances": rows})
        }
        "spotClearinghouseState" => {
            let held: Decimal = state
                .orders
                .iter()
                .filter(|o| o.status == "open" && o.buy && Kind::Spot.owns(&o.coin))
                .map(|o| o.price * (o.size - o.filled))
                .sum();
            json!({"balances": if ours { json!([
                {"coin": "USDC", "token": 0, "total": "10000.0", "hold": held.to_string(),
                    "entryNtl": "0.0"},
                {"coin": "UBTC", "token": 197, "total": "0.6", "hold": "0.1", "entryNtl": "0.0"},
                {"coin": "HYPE", "token": 150, "total": "0.0", "hold": "0.0", "entryNtl": "0.0"}
            ]) } else { json!([]) }})
        }
        "l2Book" => {
            let sides = match body["coin"].as_str()? {
                coin if state.prices.contains_key(coin) => state.book_of(coin),
                MARKET | "BTC" | "ETH" | "xyz:TSLA" => state.sides(),
                "@107" => {
                    let level = |price: &str| vec![(price.to_owned(), "10.0".to_owned())];
                    [level("63.61"), level("63.611")]
                }
                "PURR/USDC" => [Vec::new(), Vec::new()],
                _ => return Some(Value::Null),
            };
            let levels: Vec<Value> = sides
                .iter()
                .map(|side| {
                    side.iter()
                        .map(|(px, sz)| json!({"px": px, "sz": sz, "n": 1}))
                        .collect()
                })
                .collect();
            json!({"coin": body["coin"], "time": now_ms(), "levels": levels})
        }
        "frontendOpenOrders" => {
            let mut rows = extra(dex);
            if ours {
                rows.extend(
                    state
                        .orders
                        .iter()
                        .filter(|o| o.status == "open" && dex_of(&o.coin) == dex)
                        .map(FakeOrder::full),
                );
            }
            json!(rows)
        }
        "historicalOrders" => {
            // Newest first. An order that ended is listed for being opened too.
            let mut rows = Vec::new();
            for order in state.orders.iter().rev() {
                rows.push(order.state(order.full()));
                if order.status != "open" {
                    let mut opened = order.clone();
                    opened.status = "open".to_owned();
                    opened.updated_ms = order.created_ms;
                    opened.filled = Decimal::ZERO;
                    rows.push(opened.state(opened.full()));
                }
            }
            json!(rows)
        }
        "orderStatus" => {
            let asked = &body["oid"];
            let found = state.orders.iter().find(|order| match asked {
                Value::Number(id) => id.as_u64() == Some(order.id),
                Value::String(id) => {
                    !state.miss_client_lookup && order.cloid.as_deref() == Some(id)
                }
                _ => false,
            });
            let row = found.map(|order| order.state(order.full())).or_else(|| {
                state
                    .extra_orders
                    .values()
                    .flatten()
                    .find(|row| row["oid"] == *asked)
                    .map(|row| json!({"order": row, "status": "open", "statusTimestamp": 1}))
            });
            match row {
                Some(row) => json!({"status": "order", "order": row}),
                None => json!({"status": "unknownOid"}),
            }
        }
        "userFills" => json!(state.fills.iter().rev().take(2_000).collect::<Vec<_>>()),
        "userFillsByTime" => {
            // Oldest first from the start, cut at the newest end.
            let start = body["startTime"].as_i64()?;
            json!(
                state
                    .fills
                    .iter()
                    .filter(|fill| fill["time"].as_i64().unwrap_or(0) >= start)
                    .take(2_000)
                    .collect::<Vec<_>>()
            )
        }
        _ => return None,
    })
}

fn act(state: &mut State, body: &Value) -> Reply {
    let is_lost = std::mem::take(&mut state.drop_next_reply);
    let reply = carry_out(state, body);
    if is_lost { Reply::Drop } else { reply }
}

fn carry_out(state: &mut State, body: &Value) -> Reply {
    state.actions.push(body.clone());
    if let Some(kind) = state.fail_after_action.take() {
        state.answers.insert(kind, (400, json!(null)));
    }
    if state.drop_next_action {
        state.drop_next_action = false;
        return Reply::Drop;
    }
    if let Some(status) = state.fail_next_action.take() {
        return Reply::json(status, "null");
    }
    let action = &body["action"];
    let (Some(canonical), Some(nonce)) = (canonical(action), body["nonce"].as_u64()) else {
        return unparsable();
    };
    let sub_account = body["vaultAddress"].as_str().and_then(Address::parse);
    let expires_after = body["expiresAfter"].as_u64();
    let envelope = Envelope {
        nonce,
        sub_account,
        expires_after,
    };
    let part = |name: &str| {
        body["signature"][name]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let signature = Signature {
        r: part("r"),
        s: part("s"),
        v: u8::try_from(body["signature"]["v"].as_u64().unwrap_or(0)).unwrap_or(0),
    };
    let hash = action_hash(&canonical, &envelope);
    let signer_on = |chain| recover(&signing_hash(chain, &hash), &signature).map(|a| a.to_string());
    if state.any_network {
        state.testnet = signer_on(Chain::Testnet).as_deref() == Some(API_WALLET);
    }
    let chain = if state.testnet {
        Chain::Testnet
    } else {
        Chain::Mainnet
    };
    let Some(signer) = signer_on(chain) else {
        return err("Unable to recover signer");
    };
    if signer != API_WALLET || state.revoked {
        return State::wallet_error(&signer);
    }
    // The wallet's master may act for itself and for its sub-account.
    if sub_account.is_some_and(|a| a.to_string() != SUB_ACCOUNT) {
        return err("Vault not registered");
    }
    let server_now = u64::try_from(state.server_now()).unwrap_or(0);
    if !state.nonces.insert(nonce) {
        return err(&format!("Invalid nonce: duplicate nonce {nonce}"));
    }
    if nonce.abs_diff(server_now) > 24 * 60 * 60 * 1000 {
        return err("Invalid nonce");
    }
    if expires_after.is_some_and(|end| end < server_now) {
        return err("Action expired");
    }
    if action["type"] == "cancel" {
        return cancel(state, action);
    }
    if action["type"] == "updateLeverage" {
        return update_leverage(state, action);
    }
    if let Some(answer) = state.answer_create.take() {
        return Reply::json(200, json!({"status": "ok", "response": answer}).to_string());
    }
    create(state, &action["orders"][0])
}

/// The texts of these refusals are made up: the reference has none for this action.
fn update_leverage(state: &mut State, action: &Value) -> Reply {
    if let Some(text) = state.refuse_leverage.take() {
        return err(&text);
    }
    let Some(market) = market_of(state, action["asset"].as_u64()).filter(|m| m.is_perp()) else {
        return err("Invalid asset");
    };
    let cross = action["isCross"] == json!(true);
    if cross && state.isolated_only.contains(market.name) {
        return err("Cross margin is not allowed for this asset.");
    }
    let leverage = action["leverage"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok());
    let Some(leverage) = leverage.filter(|n| (1..=market.max_leverage).contains(n)) else {
        return err("Invalid leverage value");
    };
    state
        .leverage
        .insert(market.name.to_owned(), (cross, leverage));
    if state.drop_reply_after_leverage {
        state.drop_reply_after_leverage = false;
        return Reply::Drop;
    }
    Reply::json(
        200,
        json!({"status": "ok", "response": {"type": "default"}}).to_string(),
    )
}

fn create(state: &mut State, order: &Value) -> Reply {
    let refused = |text: &str| ok("order", &json!([{"error": text}]));
    if state.refuse_create {
        state.refuse_create = false;
        return refused("Order has insufficient spot balance to trade. asset=10142");
    }
    let Some(market) = market_of(state, order["a"].as_u64()) else {
        return refused("Order has invalid asset.");
    };
    if std::mem::take(&mut state.close_before_next_order) {
        state.positions.remove(market.name);
    }
    let text = |name: &str| order[name].as_str().unwrap_or_default();
    let (price, mut size) = (decimal(text("p")), decimal(text("s")));
    if price <= Decimal::ZERO || !(price % market.step_at(price)).is_zero() {
        return refused("Price must be divisible by tick size. asset=10142");
    }
    if size.normalize().scale() > market.size_decimals || size <= Decimal::ZERO {
        return refused("Order has invalid size.");
    }
    let buy = order["b"] == json!(true);
    let reduce_only = order["r"] == json!(true);
    let held = state
        .positions
        .get(market.name)
        .map_or(Decimal::ZERO, |p| p.size);
    // One that closes a whole position may be worth less.
    if price * size < Decimal::TEN && !(reduce_only && size >= held.abs()) {
        return refused("Order must have minimum value of 10 USDC. asset=10142");
    }
    if reduce_only {
        if held.is_zero() || (held > Decimal::ZERO) == buy {
            return refused("Reduce only order would increase position. asset=0");
        }
        // What the exchange does with the part that is too much is not documented.
        size = size.min(held.abs());
    } else if market.is_perp() && size > state.max_order(market.name) + held.abs() {
        return refused("Insufficient margin to place order. asset=0");
    }
    if let Some(wallet) = state.wallet.as_ref().filter(|_| !market.is_perp()) {
        let (asset, needed) = if buy {
            ("USDC", price * size)
        } else {
            (base_of(market.name), size)
        };
        let owned = wallet.get(asset).copied().unwrap_or_default();
        if needed > owned - state.held(asset) {
            return refused("Order has insufficient spot balance to trade.");
        }
    }
    if let Some(trigger) = order["t"].get("trigger") {
        let role = trigger["tpsl"].as_str().unwrap_or_default();
        let at = decimal(trigger["triggerPx"].as_str().unwrap_or_default());
        let above = (role == "sl") == buy;
        let mark = state.price_of(market.name);
        if !reduce_only || (above && mark >= at) || (!above && mark <= at) {
            return refused("Invalid TP/SL price. asset=0");
        }
        return rest_trigger(state, order, market.name, size, (at, role));
    }
    let tif = order["t"]["limit"]["tif"].as_str().unwrap_or_default();
    let levels = state.book_of(market.name)[usize::from(buy)].clone();
    let takes = |level: &str| {
        let level = decimal(level);
        if buy { level <= price } else { level >= price }
    };
    let crosses = levels.first().is_some_and(|(level, _)| takes(level));
    if tif == "Alo" && crosses {
        return refused(
            "Post only order would have immediately matched, bbo was 89999@90010. asset=10142",
        );
    }
    if tif == "Ioc" && !crosses {
        return refused(
            "Order could not immediately match against any resting orders. asset=10142",
        );
    }
    let now = now_ms();
    let id = FIRST_ORDER + state.orders.len() as u64;
    state.orders.push(FakeOrder {
        id,
        coin: market.name.to_owned(),
        cloid: order["c"].as_str().map(str::to_owned),
        buy,
        price,
        size,
        filled: Decimal::ZERO,
        tif: tif.to_owned(),
        status: "open".to_owned(),
        created_ms: now,
        updated_ms: now,
        reduce_only,
        trigger: None,
    });
    let index = state.orders.len() - 1;
    let first_fill = state.fills.len();
    let mut value = Decimal::ZERO;
    for (level, available) in levels.iter().filter(|(level, _)| takes(level)) {
        let left = size - state.orders[index].filled;
        let part = left.min(decimal(available));
        if part > Decimal::ZERO {
            value += part * decimal(level);
            state.trade(index, part, decimal(level), true);
        }
    }
    let placed = &mut state.orders[index];
    if tif == "Ioc" {
        // Done, whatever is left of it: the exchange calls that filled.
        placed.status = "filled".to_owned();
    }
    let placed = placed.clone();
    let news: Vec<Value> = state.fills[first_fill..].to_vec();
    state.announce("orderUpdates", &json!([placed.state(placed.basic())]));
    if !news.is_empty() {
        state.announce("userFills", &json!({"user": ACCOUNT, "fills": news}));
    }
    if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        return Reply::Drop;
    }
    let status = if placed.filled.is_zero() || placed.status == "open" {
        json!({"resting": {"oid": id}})
    } else {
        let average = (value / placed.filled).normalize().to_string();
        json!({"filled": {"totalSz": placed.filled.to_string(), "avgPx": average, "oid": id}})
    };
    ok("order", &json!([status]))
}

/// A stop loss or take profit that waits, as the official SDK's example of one is answered.
fn rest_trigger(
    state: &mut State,
    order: &Value,
    coin: &str,
    size: Decimal,
    (at, role): (Decimal, &str),
) -> Reply {
    let id = FIRST_ORDER + state.orders.len() as u64;
    let placed = FakeOrder {
        id,
        coin: coin.to_owned(),
        cloid: order["c"].as_str().map(str::to_owned),
        buy: order["b"] == json!(true),
        price: decimal(order["p"].as_str().unwrap_or_default()),
        size,
        filled: Decimal::ZERO,
        tif: String::new(),
        status: "open".to_owned(),
        created_ms: now_ms(),
        updated_ms: now_ms(),
        reduce_only: true,
        trigger: Some((at, role.to_owned())),
    };
    state.announce("orderUpdates", &json!([placed.state(placed.basic())]));
    state.orders.push(placed);
    if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        return Reply::Drop;
    }
    ok("order", &json!([{"resting": {"oid": id}}]))
}

fn cancel(state: &mut State, action: &Value) -> Reply {
    let mut statuses = Vec::new();
    for row in action["cancels"].as_array().into_iter().flatten() {
        let market = market_of(state, row["a"].as_u64()).map(|m| m.name);
        let refused = state.cancel_refused;
        let found = state
            .orders
            .iter_mut()
            .filter(|o| Some(o.coin.as_str()) == market && !refused)
            .find(|o| Some(o.id) == row["o"].as_u64() && o.status == "open");
        match found {
            Some(order) => {
                order.status = "canceled".to_owned();
                order.updated_ms = now_ms();
                let news = order.state(order.basic());
                state.announce("orderUpdates", &json!([news]));
                statuses.push(json!("success"));
            }
            None => statuses.push(json!({
                "error": "Order was never placed, already canceled, or filled. asset=10142"
            })),
        }
    }
    ok("cancel", &json!(statuses))
}

/// The WebSocket.
pub struct FakeStream {
    pub url: String,
    inner: Arc<StreamInner>,
    _server: LoopbackServer,
}

struct StreamInner {
    stop: AtomicBool,
    generation: AtomicU64,
    connections: AtomicU64,
    pings: AtomicU64,
    requests: Mutex<Vec<Value>>,
    /// What nobody was there to hear yet.
    outbox: Mutex<VecDeque<String>>,
    /// What each subscribed connection has still to be sent: every one of them hears everything.
    clients: Mutex<HashMap<u64, VecDeque<String>>>,
    /// Never close a connection for its age.
    lasting: AtomicBool,
    silent: AtomicBool,
    refuse: AtomicBool,
}

fn push(inner: &StreamInner, channel: &str, data: &Value) {
    let text = json!({"channel": channel, "data": data}).to_string();
    let mut clients = inner.clients.lock().expect("clients");
    if clients.is_empty() {
        inner.outbox.lock().expect("outbox").push_back(text);
        return;
    }
    for waiting in clients.values_mut() {
        waiting.push_back(text.clone());
    }
}

/// One subscribed connection. What it was not sent by its end is kept for the next, if it was the
/// only one.
struct Client<'a> {
    inner: &'a StreamInner,
    id: u64,
}

impl<'a> Client<'a> {
    fn join(inner: &'a StreamInner, id: u64) -> Self {
        let mut clients = inner.clients.lock().expect("clients");
        let missed = std::mem::take(&mut *inner.outbox.lock().expect("outbox"));
        clients.insert(id, missed);
        Self { inner, id }
    }

    fn next(&self) -> Option<String> {
        let mut clients = self.inner.clients.lock().expect("clients");
        clients.get_mut(&self.id)?.pop_front()
    }
}

impl Drop for Client<'_> {
    fn drop(&mut self) {
        let mut clients = self.inner.clients.lock().expect("clients");
        let left = clients.remove(&self.id).unwrap_or_default();
        if clients.is_empty() {
            self.inner.outbox.lock().expect("outbox").extend(left);
        }
    }
}

impl FakeStream {
    pub fn start() -> Self {
        let inner = Arc::new(StreamInner {
            stop: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            pings: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
            outbox: Mutex::new(VecDeque::new()),
            clients: Mutex::default(),
            lasting: AtomicBool::new(false),
            silent: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
        });
        let shared = Arc::clone(&inner);
        let server = LoopbackServer::start(move |stream| serve_socket(stream, &shared));
        Self {
            url: format!("ws://{}/ws", server.address()),
            inner,
            _server: server,
        }
    }

    /// The JSON requests clients sent, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.inner.requests.lock().expect("requests").clone()
    }

    pub fn connections(&self) -> u64 {
        self.inner.connections.load(Ordering::SeqCst)
    }

    /// How many pings clients sent.
    pub fn pings(&self) -> u64 {
        self.inner.pings.load(Ordering::SeqCst)
    }

    /// Where the REST fake announces its changes.
    pub fn sink(&self) -> PushSink {
        PushSink(Arc::clone(&self.inner))
    }

    /// Sends one message to the connected client.
    pub fn push(&self, channel: &str, data: &Value) {
        push(&self.inner, channel, data);
    }

    /// Closes every open connection (the client should reconnect).
    pub fn drop_connections(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Lets connections last: for hours of use by hand.
    pub fn keep_open(&self) {
        self.inner.lasting.store(true, Ordering::SeqCst);
    }

    /// From now on, say nothing: no answer, no pong.
    pub fn go_silent(&self, silent: bool) {
        self.inner.silent.store(silent, Ordering::SeqCst);
    }

    /// From now on, answer a subscription as one that cannot be read.
    pub fn refuse_subscriptions(&self, refuse: bool) {
        self.inner.refuse.store(refuse, Ordering::SeqCst);
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
    }
}

fn stream_answer(request: &Value, inner: &StreamInner) -> Option<String> {
    let answer = match request["method"].as_str()? {
        "ping" => {
            inner.pings.fetch_add(1, Ordering::SeqCst);
            json!({"channel": "pong"})
        }
        _ if inner.refuse.load(Ordering::SeqCst) => json!({"channel": "error",
            "data": format!("Error parsing JSON into valid websocket request: {request}")}),
        _ => json!({"channel": "subscriptionResponse", "data": request}),
    };
    Some(answer.to_string())
}

fn serve_socket(stream: std::net::TcpStream, inner: &StreamInner) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    let id = inner.connections.fetch_add(1, Ordering::SeqCst);
    let mut client: Option<Client> = None;
    let generation = inner.generation.load(Ordering::SeqCst);
    let mut subscriptions = 0;
    let started = Instant::now();
    loop {
        if inner.stop.load(Ordering::SeqCst)
            || inner.generation.load(Ordering::SeqCst) != generation
            // A test that forgot to stop its stream does not keep a thread for ever.
            || (started.elapsed() > Duration::from_secs(300)
                && !inner.lasting.load(Ordering::SeqCst))
        {
            let _ = socket.close(None);
            let _ = socket.flush();
            return;
        }
        let silent = inner.silent.load(Ordering::SeqCst);
        let reply = match socket.read() {
            Ok(tungstenite::Message::Text(text)) => serde_json::from_str::<Value>(text.as_str())
                .ok()
                .and_then(|request| {
                    inner
                        .requests
                        .lock()
                        .expect("requests")
                        .push(request.clone());
                    subscriptions += usize::from(request["method"] == "subscribe");
                    stream_answer(&request, inner)
                }),
            Ok(tungstenite::Message::Close(_)) => return,
            Ok(_) => None,
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(_) => return,
        };
        if silent {
            continue;
        }
        if let Some(reply) = reply
            && socket.send(tungstenite::Message::text(reply)).is_err()
        {
            return;
        }
        if subscriptions == 2 {
            let client = client.get_or_insert_with(|| Client::join(inner, id));
            if let Some(text) = client.next()
                && socket.send(tungstenite::Message::text(text)).is_err()
            {
                return;
            }
        }
    }
}

/// The fake endpoints and stream together, as the conformance suite drives them.
pub struct HyperliquidExchange {
    pub rest: FakeHyperliquid,
    pub stream: FakeStream,
}

impl HyperliquidExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeHyperliquid::start(),
            stream: FakeStream::start(),
        }
    }

    /// From now on the REST fake announces every order it creates or cancels and every trade on
    /// the stream, as Hyperliquid does. Off by default: the conformance suite announces by hand.
    pub fn announce_rest_changes(&self) {
        let sink = self.stream.sink();
        self.rest.with_state(|s| s.push_sink = Some(sink));
    }

    /// An environment that talks to this fake.
    pub fn env(&self) -> crate::adapter::Env {
        crate::adapter::Env::default()
            .with_loopback_base_url(self.rest.url())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(Duration::from_millis(1))
    }

    /// The same with a clock of the test's, which the exchange's time passes with.
    pub fn env_at(&self, clock: Arc<dyn Clock>) -> crate::adapter::Env {
        self.rest.with_state(|s| s.follow(Arc::clone(&clock)));
        self.env().with_clock(clock)
    }

    /// Sends the newest trade down the stream, and nothing about the order it was for: that is all
    /// the exchange sends when a resting order trades in part.
    pub fn announce_last_fill(&self) {
        let fill = self.rest.with_state(|s| s.fills.last().cloned());
        self.stream
            .push("userFills", &json!({"user": ACCOUNT, "fills": [fill]}));
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let mut order = self.rest.with_state(|s| s.orders[position(s, id)].clone());
        order.status = own_status(status).to_owned();
        order.filled = decimal(filled);
        order.updated_ms = now_ms();
        self.stream
            .push("orderUpdates", &json!([order.state(order.basic())]));
    }
}

impl crate::testing::conformance::Exchange for HyperliquidExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Hyperliquid
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(ACCOUNT)
    }

    fn env(&self, clock: Arc<dyn Clock>) -> crate::adapter::Env {
        self.env_at(clock)
    }

    fn draft(&self) -> crate::model::types::OrderDraft {
        use crate::model::types::{OrderDraft, OrderKind, ProductId, Side, TimeInForce};
        OrderDraft {
            product: ProductId::new(MARKET),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: decimal("0.001"),
                price: decimal(PRICE),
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
            *price = decimal("89999.5");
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
        self.rest.count("order")
    }

    fn order_ids(&self) -> Vec<String> {
        self.rest
            .with_state(|s| s.orders.iter().map(|o| o.id.to_string()).collect())
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, announce: bool) {
        let trades = self.rest.with_state(|s| s.fills.len());
        self.rest.set_order(id, status, filled);
        if !announce {
            return;
        }
        if self.rest.with_state(|s| s.fills.len()) > trades {
            self.announce_last_fill();
        }
        if own_status(status) != "open" {
            self.announce(id, status, filled);
        }
    }

    fn announce_again(&self, id: &str, status: &str, filled: &str) {
        self.announce(id, status, filled);
    }

    fn cancel_will_fail_because_filled(&self) {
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

/// The same fake as perpetuals, for the conformance suites, with the market they trade in.
pub struct PerpExchange(pub HyperliquidExchange, &'static str);

impl PerpExchange {
    /// `BTC` on the test network.
    pub fn start() -> Self {
        let exchange = HyperliquidExchange::start();
        exchange.rest.with_state(|s| s.testnet = true);
        Self(exchange, "BTC")
    }

    /// A market of the real network, where the builders' exchanges are included: `BTC` or
    /// `xyz:TSLA`.
    pub fn on_mainnet(market: &'static str) -> Self {
        Self(HyperliquidExchange::start(), market)
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        self.0.rest.with_state(f)
    }
}

impl crate::testing::conformance::Exchange for PerpExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        if self.with_state(|s| s.testnet) {
            &super::HyperliquidPerpTestnet
        } else {
            &super::HyperliquidPerp
        }
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        self.0.account()
    }

    fn env(&self, clock: Arc<dyn Clock>) -> crate::adapter::Env {
        self.0.env_at(clock)
    }

    fn draft(&self) -> crate::model::types::OrderDraft {
        crate::model::types::OrderDraft {
            product: self.1.into(),
            ..self.0.draft()
        }
    }

    fn off_increment_draft(&self) -> crate::model::types::OrderDraft {
        crate::model::types::OrderDraft {
            product: self.1.into(),
            ..self.0.off_increment_draft()
        }
    }

    fn lose_next_order_reply(&self) {
        self.0.lose_next_order_reply();
    }

    fn refuse_next_order(&self) {
        self.0.refuse_next_order();
    }

    fn orders_created(&self) -> usize {
        self.0.orders_created()
    }

    fn order_posts(&self) -> usize {
        self.0.order_posts()
    }

    fn order_ids(&self) -> Vec<String> {
        self.0.order_ids()
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, announce: bool) {
        self.0.change_order(id, status, filled, announce);
    }

    fn announce_again(&self, id: &str, status: &str, filled: &str) {
        self.0.announce_again(id, status, filled);
    }

    fn cancel_will_fail_because_filled(&self) {
        self.0.cancel_will_fail_because_filled();
    }

    fn drop_stream(&self) {
        self.0.drop_stream();
    }

    fn stream_connections(&self) -> u64 {
        self.0.stream_connections()
    }

    fn revoke_key(&self) {
        self.0.revoke_key();
    }

    fn rate_limit_next(&self, requests: usize) {
        self.0.rate_limit_next(requests);
    }
}

impl crate::testing::margin_conformance::MarginExchange for PerpExchange {
    fn set_position(&self, size: Decimal) {
        let entry = decimal(PRICE);
        self.with_state(|s| {
            if size.is_zero() {
                s.positions.remove(self.1);
            } else {
                s.positions
                    .insert(self.1.to_owned(), FakePosition { size, entry });
            }
        });
    }

    fn position(&self) -> Decimal {
        self.with_state(|s| s.positions.get(self.1).map_or(Decimal::ZERO, |p| p.size))
    }

    fn stop_price(&self) -> Decimal {
        decimal("85000")
    }

    fn thin_book(&self, size: Decimal) {
        let level = |price: &str, size: Decimal| vec![(price.to_owned(), size.to_string())];
        let sides = [level("89999", size), level("90010", size)];
        self.with_state(|s| s.book = Some(sides));
    }

    fn allow_isolated_only(&self) {
        self.with_state(|s| s.isolated_only.insert(self.1.to_owned()));
    }

    fn refuse_next_leverage(&self) {
        self.with_state(|s| s.refuse_leverage = Some("Invalid leverage value".to_owned()));
    }

    fn lose_next_leverage_reply(&self) {
        self.with_state(|s| s.drop_reply_after_leverage = true);
    }

    fn lose_next_request(&self) {
        self.with_state(|s| s.drop_next_action = true);
    }

    fn leverage_requests(&self) -> usize {
        self.0.rest.count("updateLeverage")
    }

    fn close_before_next_order(&self) {
        self.with_state(|s| s.close_before_next_order = true);
    }

    fn target_price(&self) -> Decimal {
        decimal("95000")
    }

    fn reach(&self, id: &str) {
        self.with_state(|s| s.reach(id));
    }

    fn lose_leverage_for_good(&self) {
        self.with_state(|s| {
            s.drop_next_action = true;
            s.fail_after_action = Some("activeAssetData".to_owned());
        });
    }

    fn liquidate(&self) {
        self.0.announce_rest_changes();
        self.with_state(|s| s.liquidate(self.1, "80000"));
    }
}
