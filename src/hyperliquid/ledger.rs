//! What this session has seen of the account's trades and orders.
//!
//! Hyperliquid's orders say how much of them has filled, never at what price or for what fee: that
//! is only in the trades. And a cancel must name the order's market, which an order id does not. So
//! both are remembered as they are read. The trades come from the info endpoint, newest first the
//! first time and only what is new after that: a full list weighs up to 120 of the 1,200 a minute
//! an address may use, the news 20.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use rust_decimal::Decimal;

use super::wire::OrderStateDto;
use crate::model::types::{LiveFill, LiveOrder, OrderId, OrderType};

/// The most trades and orders kept. The oldest go first.
const KEEP: usize = 10_000;

/// What the trades of one order add up to.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
    size: Decimal,
    value: Decimal,
    fees: Decimal,
}

impl Totals {
    /// Adds a trade. Figures too large to add up leave a total no order matches, so none is shown.
    fn add(&mut self, fill: &LiveFill) {
        let value = fill.size.checked_mul(fill.price);
        let sum = |held: Decimal, more: Option<Decimal>| {
            more.and_then(|more| held.checked_add(more))
                .unwrap_or(Decimal::MAX)
        };
        self.size = sum(self.size, value.map(|_| fill.size));
        self.value = sum(self.value, value);
        self.fees = sum(self.fees, Some(fill.fee));
    }
}

#[derive(Default)]
pub struct Ledger {
    /// By time, so the newest are last.
    fills: BTreeMap<(i64, String), LiveFill>,
    totals: HashMap<String, Totals>,
    /// The time of the newest trade the info endpoint has listed: where the next read starts.
    read_to_ms: Option<i64>,
    orders: HashMap<u64, OrderStateDto>,
    order_age: VecDeque<u64>,
    /// The client ids of orders this session sent as market orders.
    market: HashSet<String>,
    /// How much of an order traded as it was placed, and at what average, as its answer said.
    answered: HashMap<u64, (Decimal, Decimal)>,
}

impl Ledger {
    /// Records trades, whoever listed them. One already held changes nothing. Returns the orders
    /// that had a trade not held before.
    pub fn add_fills(&mut self, fills: impl IntoIterator<Item = LiveFill>) -> HashSet<OrderId> {
        let mut news = HashSet::new();
        for fill in fills {
            let key = (fill.time_ms, fill.id.clone());
            if self.fills.contains_key(&key) {
                continue;
            }
            let totals = self.totals.entry(fill.order_id.0.clone()).or_default();
            totals.add(&fill);
            news.insert(fill.order_id.clone());
            self.fills.insert(key, fill);
        }
        while self.fills.len() > KEEP {
            if let Some((_, gone)) = self.fills.pop_first() {
                // An order with a trade missing has no total worth stating.
                self.totals.remove(&gone.order_id.0);
            }
        }
        news
    }

    /// Where the next read of trades starts, once there has been one.
    pub fn read_to_ms(&self) -> Option<i64> {
        self.read_to_ms
    }

    /// Notes that every trade up to `time_ms` has been read.
    pub fn set_read_to(&mut self, time_ms: i64) {
        self.read_to_ms = Some(self.read_to_ms.map_or(time_ms, |held| held.max(time_ms)));
    }

    /// Every trade held, newest first.
    pub fn newest_first(&self) -> impl Iterator<Item = &LiveFill> {
        self.fills.values().rev()
    }

    /// Notes that an order was sent as a market order. Hyperliquid keeps it as a limit order at
    /// the bound it was sent with, which is no price to show.
    pub fn sent_at_market(&mut self, cloid: &str) {
        self.market.insert(cloid.to_owned());
    }

    /// Notes what the answer to an order said of its trades. The trades themselves replace it.
    pub fn note_average(&mut self, id: u64, size: Decimal, price: Decimal) {
        self.answered.insert(id, (size, price));
    }

    /// Remembers an order, unless what is held of it is newer.
    pub fn remember(&mut self, state: &OrderStateDto) {
        let id = state.order.oid;
        if self
            .orders
            .get(&id)
            .is_some_and(|held| held.status_timestamp > state.status_timestamp)
        {
            return;
        }
        if self.orders.insert(id, state.clone()).is_none() {
            self.order_age.push_back(id);
            if self.order_age.len() > KEEP
                && let Some(oldest) = self.order_age.pop_front()
            {
                self.orders.remove(&oldest);
            }
        }
    }

    pub fn order(&self, id: u64) -> Option<&OrderStateDto> {
        self.orders.get(&id)
    }

    /// How much of an order is known to have traded.
    pub fn traded(&self, order: &OrderId) -> Decimal {
        self.totals
            .get(&order.0)
            .map_or(Decimal::ZERO, |totals| totals.size)
    }

    /// Adds what the order's trades say to the order. Nothing is added while trades are missing:
    /// an average over some of them would be a wrong price.
    pub fn complete(&self, mut order: LiveOrder) -> LiveOrder {
        let at_market = order
            .client_id
            .as_ref()
            .and_then(|id| super::mapping::wire_client_id(id.as_str()))
            .is_some_and(|cloid| self.market.contains(&cloid));
        if at_market {
            order.order_type = OrderType::Market;
            order.limit_price = None;
        }
        if order.status.is_terminal() && order.filled_size.is_zero() {
            // It ended without saying whether anything traded: the trades do.
            order.filled_size = self.traded(&order.id).normalize();
        }
        if order.filled_size.is_zero() {
            return order;
        }
        if let Some(totals) = self.totals.get(&order.id.0)
            && totals.size == order.filled_size
        {
            order.filled_value = totals.value.normalize();
            order.average_price = totals
                .value
                .checked_div(totals.size)
                .map(|price| price.normalize());
            order.fees = totals.fees.normalize();
        } else if let Some((size, price)) =
            super::account::number(&order.id).and_then(|id| self.answered.get(&id))
            && *size == order.filled_size
        {
            order.filled_value = size.checked_mul(*price).unwrap_or_default().normalize();
            order.average_price = Some(price.normalize());
        }
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{ProductId, Side};

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn fill(id: &str, order: &str, price: &str, size: &str, time_ms: i64) -> LiveFill {
        LiveFill {
            id: id.to_owned(),
            order_id: OrderId::new(order),
            product: ProductId::new("@107"),
            side: Side::Buy,
            price: d(price),
            size: d(size),
            fee: d("0.01"),
            liquidity: None,
            time_ms,
            cause: Default::default(),
        }
    }

    fn state(oid: u64, filled: &str) -> OrderStateDto {
        serde_json::from_value(serde_json::json!({
            "order": {"coin": "@107", "side": "B", "limitPx": "70", "origSz": "3", "oid": oid,
                "sz": (d("3") - d(filled)).to_string(), "timestamp": 1, "orderType": "Limit",
                "tif": "Ioc", "cloid": "0x0123456789abcdef0123456789abcdef"},
            "status": "open", "statusTimestamp": 2
        }))
        .unwrap()
    }

    fn order(filled: &str) -> LiveOrder {
        super::super::mapping::live_order(&state(5, filled).order, "open", 2).unwrap()
    }

    #[test]
    fn an_orders_price_is_the_average_of_its_trades_once_all_are_known() {
        let mut ledger = Ledger::default();
        ledger.add_fills([fill("a", "5", "60", "1", 1)]);
        assert_eq!(ledger.complete(order("1")).average_price, Some(d("60")));
        // The order says 3 filled and one trade is missing.
        assert_eq!(ledger.complete(order("3")).average_price, None);
        ledger.add_fills([fill("b", "5", "63", "2", 2), fill("a", "5", "60", "1", 1)]);
        let whole = ledger.complete(order("3"));
        assert_eq!(whole.average_price, Some(d("62")));
        assert_eq!(whole.filled_value, d("186"));
        assert_eq!(whole.fees, d("0.02"), "a repeated trade counts once");
    }

    #[test]
    fn an_order_that_ended_without_saying_what_traded_is_told_by_its_trades() {
        let mut ledger = Ledger::default();
        let ended = |ledger: &Ledger| {
            let row = state(5, "1").order;
            ledger
                .complete(super::super::mapping::live_order(&row, "reduceOnlyCanceled", 2).unwrap())
        };
        assert_eq!(ended(&ledger).filled_size, Decimal::ZERO);
        ledger.add_fills([fill("a", "5", "60", "0.5", 1)]);
        let told = ended(&ledger);
        assert_eq!(told.filled_size, d("0.5"));
        assert_eq!(told.average_price, Some(d("60")));
    }

    #[test]
    fn the_answer_to_an_order_gives_its_price_until_its_trades_are_read() {
        let mut ledger = Ledger::default();
        ledger.note_average(5, d("3"), d("61.5"));
        assert_eq!(ledger.complete(order("3")).average_price, Some(d("61.5")));
        // More has filled since: the answer no longer covers it.
        assert_eq!(ledger.complete(order("2")).average_price, None);
        ledger.add_fills([fill("a", "5", "61", "3", 1)]);
        assert_eq!(ledger.complete(order("3")).average_price, Some(d("61")));
    }

    #[test]
    fn a_market_order_never_shows_the_bound_it_was_sent_with() {
        let mut ledger = Ledger::default();
        assert_eq!(ledger.complete(order("0")).limit_price, Some(d("70")));
        ledger.sent_at_market("0x0123456789abcdef0123456789abcdef");
        let shown = ledger.complete(order("0"));
        assert_eq!(
            (shown.order_type, shown.limit_price),
            (OrderType::Market, None)
        );
    }

    #[test]
    fn what_is_kept_is_bounded_and_an_order_with_a_forgotten_trade_has_no_average() {
        let mut ledger = Ledger::default();
        ledger.add_fills([fill("first", "5", "60", "1", 0)]);
        for n in 1..=KEEP {
            let time = i64::try_from(n).unwrap();
            ledger.add_fills([fill(&n.to_string(), "6", "60", "1", time)]);
        }
        assert_eq!(ledger.fills.len(), KEEP);
        assert_eq!(ledger.complete(order("1")).average_price, None);
        assert_eq!(ledger.newest_first().next().unwrap().id, KEEP.to_string());
        for oid in 0..=KEEP as u64 {
            ledger.remember(&state(oid, "0"));
        }
        assert!(ledger.order(0).is_none() && ledger.order(1).is_some());
    }

    #[test]
    fn the_mark_of_what_was_read_never_goes_back() {
        let mut ledger = Ledger::default();
        assert_eq!(ledger.read_to_ms(), None);
        ledger.set_read_to(5);
        ledger.set_read_to(3);
        assert_eq!(ledger.read_to_ms(), Some(5));
    }
}
