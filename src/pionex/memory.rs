//! What a connection has learned of the account, which Pionex's per-market lists need.
//!
//! Pionex lists orders and trades one market at a time and has no list of the whole account. A
//! list of "everything" therefore asks the markets the account is known to use:
//!
//! * those of orders seen on this connection (placed, read, or reported by the stream);
//! * those a balance points at. An open sale freezes the coin it sells, which names the market up
//!   to its quote coin; an open buy freezes the quote coin, which does not name it, so the coins
//!   held are tried first and then ([`Memory::next_to_search`]) the busiest markets, a few at a
//!   time.
//!
//! Reading them all at once would hold up an order or a cancel for many seconds, so each read of the
//! open orders asks a few markets, those waiting longest first, and the open orders of the others
//! are the ones last seen there, which the stream and every single order read keep current.
//!
//! What this cannot do is say at once that nothing else is open: `docs/pionex.md` states the limit.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use rust_decimal::Decimal;

use super::wire::{BalanceDto, parse_decimal};
use crate::model::types::{LiveOrder, OrderId, OrderSize, OrderStatus, ProductSpec, Side};

/// How many markets are read one round after the other, without waiting for the next regular one.
const SOON: usize = 12;

/// The rules of a market that [`ProductSpec`] has no place for.
#[derive(Clone, Debug, PartialEq)]
pub struct Rules {
    pub base: String,
    pub quote: String,
    pub base_step: Decimal,
    /// The limits of a limit order's size. The specification carries the wider of these and a
    /// market sale's, so neither order is refused by the other's limit.
    pub min_limit: Option<Decimal>,
    pub max_limit: Option<Decimal>,
    /// The limits of a market sale.
    pub min_sale: Option<Decimal>,
    pub max_sale: Option<Decimal>,
    /// The highest price of a buy and the lowest of a sale, as multiples of the market's price.
    pub buy_ceiling: Option<Decimal>,
    pub sell_floor: Option<Decimal>,
}

/// The market list and when it was read.
#[derive(Clone, Debug)]
pub struct Catalogue {
    pub read_ms: i64,
    pub specs: Vec<ProductSpec>,
}

/// A search for the market of a buy that froze money and is in no market known.
#[derive(Debug, Default)]
struct Search {
    quote: String,
    unexplained: Decimal,
    /// The markets still to ask, the busiest first.
    queue: VecDeque<String>,
}

#[derive(Default)]
pub struct Memory {
    /// Markets an order was seen in, and when one last did something there (Pionex's time).
    markets: BTreeMap<String, i64>,
    /// The orders last seen open.
    open: BTreeMap<OrderId, LiveOrder>,
    /// The orders seen ended. A list read a moment before an order's end can arrive after it.
    ended: HashSet<OrderId>,
    /// When, in order of reading, each market's open orders were last read.
    asked: HashMap<String, u64>,
    reads: u64,
    /// How many times the open orders were read to the end.
    rounds: u64,
    /// The coins held: free and frozen.
    holdings: BTreeMap<String, (Decimal, Decimal)>,
    rules: HashMap<String, Rules>,
    pub catalogue: Option<Catalogue>,
    search: Search,
    /// Grows when the markets worth following on the stream may have changed.
    revision: u64,
}

/// The order in which the markets of one coin are tried.
fn quote_rank(quote: &str) -> usize {
    super::mapping::QUOTES
        .iter()
        .position(|known| *known == quote)
        .unwrap_or(usize::MAX)
}

fn push_new(list: &mut Vec<String>, more: impl IntoIterator<Item = String>) {
    for market in more {
        if !list.contains(&market) {
            list.push(market);
        }
    }
}

impl Memory {
    /// An order did something in `market` at `at_ms`. Seeing an old one again changes nothing.
    pub fn saw_order_in(&mut self, market: &str, at_ms: i64) {
        match self.markets.get_mut(market) {
            Some(last) => *last = (*last).max(at_ms),
            None => {
                self.markets.insert(market.to_owned(), at_ms);
                self.revision += 1;
            }
        }
    }

    /// Takes an order as Pionex reported it just now.
    pub fn note_order(&mut self, order: &LiveOrder) {
        self.saw_order_in(
            order.product.as_str(),
            order.updated_ms.or(order.created_ms).unwrap_or_default(),
        );
        if order.status.is_terminal() {
            self.open.remove(&order.id);
            self.ended.insert(order.id.clone());
        } else if order.status != OrderStatus::Unknown
            && !self.ended.contains(&order.id)
            && self
                .open
                .get(&order.id)
                .is_none_or(|held| held.updated_ms <= order.updated_ms)
        {
            self.open.insert(order.id.clone(), order.clone());
        }
    }

    /// Pionex has no such order.
    pub fn drop_order(&mut self, id: &OrderId) {
        self.open.remove(id);
    }

    /// The open orders of `market` are about to be listed: those seen there before are replaced.
    pub fn replace_open(&mut self, market: &str) {
        self.reads += 1;
        self.asked.insert(market.to_owned(), self.reads);
        self.open
            .retain(|_, order| order.product.as_str() != market);
    }

    /// The orders last seen open, in every market.
    pub fn open_orders(&self) -> Vec<LiveOrder> {
        self.open.values().cloned().collect()
    }

    /// The next `count` markets to read the open orders of: those never read, the likeliest first,
    /// then those read longest ago.
    pub fn next_to_ask(&self, count: usize) -> Vec<String> {
        let mut markets = self.order_markets(usize::MAX);
        markets.sort_by_key(|market| self.asked.get(market).copied().unwrap_or(0));
        markets.truncate(count);
        markets
    }

    /// Whether one of the likeliest markets was not read since [`Memory::look_again`].
    pub fn more_to_ask(&self) -> bool {
        self.order_markets(SOON)
            .iter()
            .any(|market| !self.asked.contains_key(market))
    }

    /// Something happened that no message told of: every market is worth reading again.
    pub fn look_again(&mut self) {
        self.asked.clear();
    }

    pub fn end_round(&mut self) {
        self.rounds += 1;
    }

    pub fn rounds(&self) -> u64 {
        self.rounds
    }

    /// Pionex no longer has this market.
    pub fn forget(&mut self, market: &str) {
        self.markets.remove(market);
        self.rules.remove(market);
        self.asked.remove(market);
        self.open
            .retain(|_, order| order.product.as_str() != market);
    }

    /// What is held now replaces what was held before.
    pub fn set_balances(&mut self, rows: &[BalanceDto]) {
        self.holdings.clear();
        self.update_balances(rows);
        self.revision += 1;
    }

    /// Takes the coins a message names, and says whether what is frozen of any of them changed:
    /// an order was placed, filled or cancelled somewhere.
    pub fn update_balances(&mut self, rows: &[BalanceDto]) -> bool {
        let mut moved = false;
        for row in rows.iter().filter(|row| !row.coin.is_empty()) {
            let amount = |text: &str| parse_decimal(text).unwrap_or(Decimal::ZERO);
            let coin = row.coin.to_ascii_uppercase();
            let (free, frozen) = (amount(&row.free), amount(&row.frozen));
            moved |= self.frozen(&coin) != frozen;
            if free + frozen > Decimal::ZERO {
                self.holdings.insert(coin, (free, frozen));
            } else {
                self.holdings.remove(&coin);
            }
        }
        if moved {
            self.revision += 1;
        }
        moved
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn set_rules(&mut self, market: &str, rules: Rules) {
        self.rules.insert(market.to_owned(), rules);
    }

    pub fn rules(&self, market: &str) -> Option<&Rules> {
        self.rules.get(market)
    }

    fn frozen(&self, coin: &str) -> Decimal {
        self.holdings
            .get(coin)
            .map_or(Decimal::ZERO, |(_, frozen)| *frozen)
    }

    /// The markets orders were seen in, the one where something happened last first.
    fn known(&self) -> Vec<String> {
        let mut seen: Vec<(&String, &i64)> = self.markets.iter().collect();
        seen.sort_by(|a, b| b.1.cmp(a.1));
        seen.into_iter().map(|(market, _)| market.clone()).collect()
    }

    /// The markets whose base coin is held and that `wanted` picks, by coin and then by quote.
    fn held(&self, wanted: impl Fn(&Rules) -> bool) -> Vec<String> {
        let mut found: Vec<(&str, usize, &String)> = self
            .rules
            .iter()
            .filter(|(_, rules)| self.holdings.contains_key(&rules.base) && wanted(rules))
            .map(|(market, rules)| (rules.base.as_str(), quote_rank(&rules.quote), market))
            .collect();
        found.sort();
        found
            .into_iter()
            .map(|(_, _, market)| market.clone())
            .collect()
    }

    /// The markets an open order may be in, the likeliest first.
    pub fn order_markets(&self, cap: usize) -> Vec<String> {
        let mut markets = self.held(|rules| self.frozen(&rules.base) > Decimal::ZERO);
        push_new(&mut markets, self.known());
        push_new(
            &mut markets,
            self.held(|rules| self.frozen(&rules.quote) > Decimal::ZERO),
        );
        markets.truncate(cap);
        markets
    }

    /// The markets the account's past orders and trades may be in: the ones known, then the first
    /// market of every coin held.
    pub fn past_markets(&self, cap: usize) -> Vec<String> {
        let mut markets = self.known();
        let mut coin = String::new();
        let first_of_each = self
            .held(|_| true)
            .into_iter()
            .filter(|market| {
                let base = self.rules.get(market).map(|rules| rules.base.clone());
                let new = base.as_deref() != Some(coin.as_str());
                coin = base.unwrap_or_default();
                new
            })
            .collect::<Vec<_>>();
        push_new(&mut markets, first_of_each);
        markets.truncate(cap);
        markets
    }

    /// The quote coin that is frozen for buys nobody listed, and how much of it. A little is always
    /// left over: fees, and orders read a moment later.
    pub fn unexplained(&self) -> Option<(String, Decimal)> {
        super::mapping::QUOTES.iter().find_map(|quote| {
            let frozen = self.frozen(quote);
            if frozen <= Decimal::ZERO {
                return None;
            }
            let mut explained = Decimal::ZERO;
            for order in self.open.values() {
                let Some((base, order_quote)) =
                    super::mapping::split_symbol(order.product.as_str())
                else {
                    continue;
                };
                match (order.side, order.size, order.limit_price) {
                    (Side::Buy, Some(OrderSize::Base(_)), Some(price)) if order_quote == *quote => {
                        explained += order
                            .remaining_base()
                            .and_then(|left| left.checked_mul(price))
                            .unwrap_or(Decimal::ZERO);
                    }
                    // A sale of BTC or ETH freezes the same coin that other markets are quoted in.
                    (Side::Sell, ..) if base == *quote => {
                        explained += order.remaining_base().unwrap_or(Decimal::ZERO);
                    }
                    _ => {}
                }
            }
            let left = frozen - explained;
            (left > frozen * Decimal::new(2, 2)).then(|| ((*quote).to_owned(), left))
        })
    }

    /// Whether the search for `unexplained` is a new one, which needs the markets in order of
    /// their turnover ([`Memory::start_search`]).
    pub fn search_is_new(&self, quote: &str, unexplained: Decimal) -> bool {
        self.search.quote != quote
            || (self.search.unexplained - unexplained).abs() > unexplained * Decimal::new(2, 2)
    }

    /// Starts a search in every market of `quote`. `turnover` is what each traded in a day.
    pub fn start_search(
        &mut self,
        quote: &str,
        unexplained: Decimal,
        turnover: &HashMap<String, Decimal>,
    ) {
        let mut markets: Vec<&String> = self
            .rules
            .iter()
            .filter(|(_, rules)| rules.quote == quote)
            .map(|(market, _)| market)
            .collect();
        markets.sort_by(|a, b| {
            let of = |market: &String| turnover.get(market).copied().unwrap_or(Decimal::ZERO);
            of(b).cmp(&of(a)).then_with(|| a.cmp(b))
        });
        self.search = Search {
            quote: quote.to_owned(),
            unexplained,
            queue: markets.into_iter().cloned().collect(),
        };
    }

    /// The next `count` markets of the search, without those just read. Empty when every market was
    /// searched: that is not repeated until the amount changes.
    pub fn next_to_search(&mut self, count: usize, just_read: &[String]) -> Vec<String> {
        self.search
            .queue
            .retain(|market| !just_read.contains(market));
        self.search.queue.iter().take(count).cloned().collect()
    }

    /// `market` was read for the search. One whose read failed is still in it.
    pub fn searched(&mut self, market: &str) {
        self.search.queue.retain(|waiting| waiting != market);
    }

    /// Everything frozen is accounted for.
    pub fn end_search(&mut self) {
        self.search = Search::default();
    }

    pub fn is_searching(&self) -> bool {
        !self.search.queue.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn balance(coin: &str, free: &str, frozen: &str) -> BalanceDto {
        BalanceDto {
            coin: coin.to_owned(),
            free: free.to_owned(),
            frozen: frozen.to_owned(),
        }
    }

    fn memory(balances: &[BalanceDto]) -> Memory {
        let mut memory = Memory::default();
        for market in ["BTC_USDT", "BTC_USDC", "ETH_USDT", "ETH_BTC", "SOL_USDT"] {
            let (base, quote) = market.split_once('_').unwrap();
            memory.set_rules(
                market,
                Rules {
                    base: base.to_owned(),
                    quote: quote.to_owned(),
                    base_step: d("0.0001"),
                    min_limit: None,
                    max_limit: None,
                    min_sale: None,
                    max_sale: None,
                    buy_ceiling: None,
                    sell_floor: None,
                },
            );
        }
        memory.set_balances(balances);
        memory
    }

    #[test]
    fn a_frozen_coin_names_its_markets_and_a_frozen_quote_those_of_what_is_held() {
        // Nothing frozen: only the markets orders were seen in, the latest first.
        let mut idle = memory(&[balance("BTC", "1", "0"), balance("USDT", "5", "0")]);
        assert!(idle.order_markets(9).is_empty());
        idle.saw_order_in("ETH_USDT", 1);
        idle.saw_order_in("SOL_USDT", 2);
        // An old order seen again is nothing new there.
        idle.saw_order_in("ETH_USDT", 1);
        assert_eq!(idle.order_markets(9), ["SOL_USDT", "ETH_USDT"]);
        // An open sale of ETH: both of its markets, before anything else.
        let mut selling = memory(&[balance("ETH", "0", "1")]);
        selling.saw_order_in("SOL_USDT", 1);
        assert_eq!(
            selling.order_markets(9),
            ["ETH_USDT", "ETH_BTC", "SOL_USDT"]
        );
        // An open buy: the coins held in that quote.
        let buying = memory(&[
            balance("BTC", "1", "0"),
            balance("ETH", "1", "0"),
            balance("USDT", "0", "5"),
        ]);
        assert_eq!(buying.order_markets(9), ["BTC_USDT", "ETH_USDT"]);
        assert_eq!(buying.order_markets(1), ["BTC_USDT"]);
    }

    #[test]
    fn open_orders_are_read_a_few_markets_at_a_time_until_all_were() {
        let mut memory = memory(&[]);
        for (at, market) in ["BTC_USDT", "ETH_USDT", "SOL_USDT"].into_iter().enumerate() {
            memory.saw_order_in(market, at as i64);
        }
        memory.note_order(&buy(1, "BTC_USDT", "1", "40"));
        let first = memory.next_to_ask(2);
        assert_eq!(first, ["SOL_USDT", "ETH_USDT"]);
        for market in &first {
            memory.replace_open(market);
        }
        assert!(memory.more_to_ask());
        // What was seen in the market not read yet still stands.
        assert_eq!(memory.open_orders().len(), 1);
        assert_eq!(memory.next_to_ask(2), ["BTC_USDT", "SOL_USDT"]);
        memory.replace_open("BTC_USDT");
        assert!(memory.open_orders().is_empty() && !memory.more_to_ask());
        memory.look_again();
        assert!(memory.more_to_ask());
    }

    #[test]
    fn an_order_that_ended_is_not_open_again_in_a_list_read_before_its_end() {
        let mut memory = memory(&[]);
        let open = buy(1, "BTC_USDT", "1", "40");
        let mut ended = open.clone();
        ended.status = OrderStatus::Cancelled;
        memory.note_order(&open);
        memory.note_order(&ended);
        memory.replace_open("BTC_USDT");
        memory.note_order(&open);
        assert!(memory.open_orders().is_empty());
    }

    #[test]
    fn past_trades_are_looked_for_in_one_market_of_each_coin_held() {
        let mut memory = memory(&[balance("BTC", "1", "0"), balance("ETH", "1", "0")]);
        assert_eq!(memory.past_markets(9), ["BTC_USDT", "ETH_USDT"]);
        memory.saw_order_in("ETH_BTC", 1);
        assert_eq!(memory.past_markets(9), ["ETH_BTC", "BTC_USDT", "ETH_USDT"]);
        memory.forget("ETH_BTC");
        assert_eq!(memory.past_markets(9), ["BTC_USDT", "ETH_USDT"]);
    }

    #[test]
    fn a_change_of_what_is_frozen_is_noticed_and_a_repeat_is_not() {
        let mut memory = memory(&[balance("USDT", "10", "0"), balance("BTC", "1", "0")]);
        assert!(!memory.update_balances(&[balance("USDT", "9", "0")]));
        assert!(memory.update_balances(&[balance("USDT", "4", "5")]));
        assert!(!memory.update_balances(&[balance("USDT", "4", "5")]));
        // The coins a message does not name are as they were.
        assert_eq!(memory.order_markets(9), ["BTC_USDT"]);
    }

    fn buy(number: u64, market: &str, size: &str, price: &str) -> LiveOrder {
        super::super::mapping::live_order(
            &serde_json::from_value(serde_json::json!({"orderId": number, "symbol": market,
                "type": "LIMIT", "side": "BUY", "size": size, "price": price, "status": "OPEN"}))
            .unwrap(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn money_frozen_for_a_buy_nobody_listed_is_searched_for_once_by_turnover() {
        let mut memory = memory(&[balance("USDT", "0", "100")]);
        // Explained but for a fee: nothing to look for.
        memory.note_order(&buy(1, "SOL_USDT", "1", "99.5"));
        assert_eq!(memory.unexplained(), None);
        memory.replace_open("SOL_USDT");
        memory.note_order(&buy(2, "SOL_USDT", "1", "40"));
        memory.note_order(&buy(3, "ETH_BTC", "1", "60"));
        let (quote, left) = memory.unexplained().unwrap();
        assert_eq!((quote.as_str(), left), ("USDT", d("60")));
        assert!(memory.search_is_new(&quote, left));
        let turnover = HashMap::from([
            ("ETH_USDT".to_owned(), d("9")),
            ("BTC_USDT".to_owned(), d("8")),
        ]);
        memory.start_search(&quote, left, &turnover);
        let asked = ["ETH_USDT".to_owned()];
        assert_eq!(memory.next_to_search(1, &asked), ["BTC_USDT"]);
        // Its read failed: it is still to do.
        assert_eq!(memory.next_to_search(1, &asked), ["BTC_USDT"]);
        memory.searched("BTC_USDT");
        assert_eq!(memory.next_to_search(2, &asked), ["SOL_USDT"]);
        memory.searched("SOL_USDT");
        assert!(memory.next_to_search(2, &asked).is_empty());
        // The same amount is not searched for again; another one is.
        assert!(!memory.search_is_new(&quote, left));
        assert!(memory.search_is_new(&quote, d("30")));
    }
}
