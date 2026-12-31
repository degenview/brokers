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
//! What this cannot do is say at once that nothing else is open: `docs/pionex.md` states the limit.

use std::collections::{BTreeMap, HashMap, VecDeque};

use rust_decimal::Decimal;

use super::wire::{BalanceDto, parse_decimal};
use crate::model::types::{LiveOrder, OrderSize, ProductSpec, Side};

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
    /// Markets an order was seen in, and a number that grows with every sighting.
    markets: BTreeMap<String, u64>,
    sightings: u64,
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
    pub fn saw_order_in(&mut self, market: &str) {
        self.sightings += 1;
        if self
            .markets
            .insert(market.to_owned(), self.sightings)
            .is_none()
        {
            self.revision += 1;
        }
    }

    /// Pionex no longer has this market.
    pub fn forget(&mut self, market: &str) {
        self.markets.remove(market);
        self.rules.remove(market);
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

    /// The markets orders were seen in, the latest first.
    fn known(&self) -> Vec<String> {
        let mut seen: Vec<(&String, &u64)> = self.markets.iter().collect();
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

    /// The quote coin that is frozen for buys nobody listed, and how much of it. `open` is every
    /// open order found. A little is always left over: fees, and orders read a moment later.
    pub fn unexplained(&self, open: &[LiveOrder]) -> Option<(String, Decimal)> {
        super::mapping::QUOTES.iter().find_map(|quote| {
            let frozen = self.frozen(quote);
            if frozen <= Decimal::ZERO {
                return None;
            }
            let mut explained = Decimal::ZERO;
            for order in open {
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

    /// The next `count` markets of the search that are not in `asked`. Empty when every market was
    /// asked: the search is not repeated until the amount changes.
    pub fn next_to_search(&mut self, count: usize, asked: &[String]) -> Vec<String> {
        let mut next = Vec::with_capacity(count);
        while next.len() < count {
            let Some(market) = self.search.queue.pop_front() else {
                break;
            };
            if !asked.contains(&market) {
                next.push(market);
            }
        }
        next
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
        idle.saw_order_in("ETH_USDT");
        idle.saw_order_in("SOL_USDT");
        assert_eq!(idle.order_markets(9), ["SOL_USDT", "ETH_USDT"]);
        // An open sale of ETH: both of its markets, before anything else.
        let mut selling = memory(&[balance("ETH", "0", "1")]);
        selling.saw_order_in("SOL_USDT");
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
    fn past_trades_are_looked_for_in_one_market_of_each_coin_held() {
        let mut memory = memory(&[balance("BTC", "1", "0"), balance("ETH", "1", "0")]);
        assert_eq!(memory.past_markets(9), ["BTC_USDT", "ETH_USDT"]);
        memory.saw_order_in("ETH_BTC");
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

    fn buy(market: &str, size: &str, price: &str) -> LiveOrder {
        super::super::mapping::live_order(
            &serde_json::from_value(serde_json::json!({"orderId": 1, "symbol": market,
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
        assert_eq!(memory.unexplained(&[buy("SOL_USDT", "1", "99.5")]), None);
        let (quote, left) = memory
            .unexplained(&[buy("SOL_USDT", "1", "40"), buy("ETH_BTC", "1", "60")])
            .unwrap();
        assert_eq!((quote.as_str(), left), ("USDT", d("60")));
        assert!(memory.search_is_new(&quote, left));
        let turnover = HashMap::from([
            ("ETH_USDT".to_owned(), d("9")),
            ("BTC_USDT".to_owned(), d("8")),
        ]);
        memory.start_search(&quote, left, &turnover);
        let asked = ["ETH_USDT".to_owned()];
        assert_eq!(memory.next_to_search(1, &asked), ["BTC_USDT"]);
        assert_eq!(memory.next_to_search(2, &asked), ["SOL_USDT"]);
        assert!(memory.next_to_search(2, &asked).is_empty());
        // The same amount is not searched for again; another one is.
        assert!(!memory.search_is_new(&quote, left));
        assert!(memory.search_is_new(&quote, d("30")));
    }
}
