//! The fake exchange as something to play with: prices that move, balances that change, and commands
//! that make happen what an exchange or its user would do elsewhere. For trying an application by
//! hand, with no network (`examples/hyperliquid_mock.rs`), and for tests that want an exchange with
//! money in it.

use std::collections::{HashMap, HashSet};

use rust_decimal::Decimal;
use serde_json::json;

use super::fake::{ACCOUNT, HyperliquidExchange, MARKET, State};
use super::mapping::Kind;

/// The perpetual that allows isolated margin only.
pub const ISOLATED_MARKET: &str = "SOL";
/// What the commands are, for a person.
pub const HELP: &str = "\
state                          balances, positions, orders and prices
price MARKET PRICE             move a market: stops and targets fire, resting orders it reaches fill
fill ORDER SIZE                trade SIZE of a resting order (ORDER: its number, or last)
close MARKET                   close the position, as if on the exchange's own site
leverage MARKET cross|isolated N   change leverage, as if on the site
liquidate MARKET               liquidate the position
unified AMOUNT                 one balance for spot and perpetuals, with AMOUNT of USDC in it
lose answer                    carry out the next order, cancel or leverage change, lose the answer
lose request                   lose the next one before it arrives
refuse                         refuse the next order
drop                           drop the stream (the application should reconnect)
help                           this";

const START: [(&str, &str); 6] = [
    (MARKET, "90000"),
    ("@107", "63.6"),
    ("PURR/USDC", "0.07"),
    ("BTC", "90000"),
    ("ETH", "3000"),
    (ISOLATED_MARKET, "150"),
];

fn decimal(text: &str) -> Option<Decimal> {
    text.parse().ok().filter(|value| *value > Decimal::ZERO)
}

impl HyperliquidExchange {
    /// An exchange with 10,000 to spend on each side, that takes both networks' signatures at one
    /// address and announces everything it does.
    pub fn start_play() -> Self {
        let exchange = Self::start();
        exchange.stream.keep_open();
        exchange.announce_rest_changes();
        exchange.rest.with_state(|state| {
            state.any_network = true;
            state.isolated_only = HashSet::from([ISOLATED_MARKET.to_owned()]);
            state.equity = Some(Decimal::from(10_000));
            state.wallet = Some(HashMap::from([
                ("USDC".to_owned(), Decimal::from(10_000)),
                ("UBTC".to_owned(), Decimal::new(5, 1)),
                ("HYPE".to_owned(), Decimal::from(10)),
                ("PURR".to_owned(), Decimal::from(5_000)),
            ]));
            state.prices = START
                .iter()
                .filter_map(|(coin, price)| Some(((*coin).to_owned(), decimal(price)?)))
                .collect();
        });
        exchange
    }

    /// Does what one line of [`HELP`] says and answers what came of it.
    pub fn command(&self, line: &str) -> String {
        let words: Vec<&str> = line.split_whitespace().collect();
        let done = match words.as_slice() {
            ["state"] | [] => return self.rest.with_state(|s| s.describe()),
            ["price", coin, price] => match decimal(price) {
                Some(price) => self.rest.with_state(|s| s.move_price(coin, price)),
                None => Err("that is not a price".to_owned()),
            },
            ["fill", order, size] => match decimal(size) {
                Some(size) => self.rest.with_state(|s| s.fill_part(order, size)),
                None => Err("that is not a size".to_owned()),
            },
            ["close", coin] => self.rest.with_state(|s| s.close_elsewhere(coin)),
            ["leverage", coin, mode @ ("cross" | "isolated"), leverage] => match leverage.parse() {
                Ok(leverage) => self
                    .rest
                    .with_state(|s| s.set_elsewhere(coin, *mode == "cross", leverage)),
                Err(_) => Err("that is not a whole number".to_owned()),
            },
            ["liquidate", coin] => self.rest.with_state(|s| {
                let price = s.price_of(coin).to_string();
                if !s.positions.contains_key(*coin) {
                    return Err(format!("there is no position in {coin}"));
                }
                s.liquidate(coin, &price);
                Ok(format!("{coin} liquidated at {price}"))
            }),
            ["unified", amount] => match decimal(amount) {
                Some(amount) => self.rest.with_state(|s| {
                    s.mode = Some("unifiedAccount".to_owned());
                    s.wallet
                        .get_or_insert_default()
                        .insert("USDC".to_owned(), amount);
                    Ok(format!("one balance of {amount} USDC"))
                }),
                None => Err("that is not an amount".to_owned()),
            },
            ["lose", "answer"] => {
                self.rest.with_state(|s| s.drop_next_reply = true);
                Ok("the next answer will be lost".to_owned())
            }
            ["lose", "request"] => {
                self.rest.with_state(|s| s.drop_next_action = true);
                Ok("the next request will be lost".to_owned())
            }
            ["refuse"] => {
                self.rest.with_state(|s| s.refuse_create = true);
                Ok("the next order will be refused".to_owned())
            }
            ["drop"] => {
                self.stream.drop_connections();
                Ok("the stream was dropped".to_owned())
            }
            ["help"] => return HELP.to_owned(),
            _ => Err(format!("not understood\n{HELP}")),
        };
        done.unwrap_or_else(|why| format!("nothing done: {why}"))
    }
}

/// What the orders were before something happened, to tell what changed.
struct Before {
    statuses: Vec<String>,
    fills: usize,
}

impl State {
    fn before(&self) -> Before {
        Before {
            statuses: self.orders.iter().map(|o| o.status.clone()).collect(),
            fills: self.fills.len(),
        }
    }

    /// Announces what changed: the orders whose state is another one, then the trades. A resting
    /// order that traded in part is only told by its trade, as on the exchange.
    fn announce_since(&self, before: &Before) -> String {
        let orders: Vec<_> = self
            .orders
            .iter()
            .enumerate()
            .filter(|(index, order)| before.statuses.get(*index) != Some(&order.status))
            .map(|(_, order)| order.told())
            .collect();
        let fills = &self.fills[before.fills..];
        let text = format!(
            "{} order(s) changed, {} trade(s)",
            orders.len(),
            fills.len()
        );
        if !orders.is_empty() {
            self.announce("orderUpdates", &json!(orders));
        }
        if !fills.is_empty() {
            self.announce("userFills", &json!({"user": ACCOUNT, "fills": fills}));
        }
        text
    }

    /// Trades an order at `price` as far as it may: a reduce-only one no further than its position.
    fn trade_all(&mut self, index: usize, price: Decimal) {
        let order = self.orders[index].clone();
        let mut size = order.size - order.filled;
        if order.reduce_only {
            let held = self
                .positions
                .get(&order.coin)
                .map_or(Decimal::ZERO, |p| p.size);
            size = size.min(held.abs());
        }
        if size > Decimal::ZERO {
            self.trade(index, size, price, false);
        }
        if order.trigger.is_some() && self.orders[index].status == "open" {
            // Done, whatever is left of it.
            "filled".clone_into(&mut self.orders[index].status);
        }
    }

    /// Moves a market. Whatever waits for a price that this one reaches goes off, in the order it
    /// was placed.
    pub fn move_price(&mut self, coin: &str, price: Decimal) -> Result<String, String> {
        if !self.prices.contains_key(coin) {
            return Err(format!("there is no market {coin}"));
        }
        let price = self.on_step(coin, price);
        let before = self.before();
        self.prices.insert(coin.to_owned(), price);
        for index in 0..self.orders.len() {
            let order = self.orders[index].clone();
            if order.coin != coin || order.status != "open" {
                continue;
            }
            match &order.trigger {
                Some((at, role)) => {
                    let above = (role == "sl") == order.buy;
                    if (above && price < *at) || (!above && price > *at) {
                        continue;
                    }
                    if (order.buy && price > order.price) || (!order.buy && price < order.price) {
                        // The market jumped past the worst price it may trade at.
                        "canceled".clone_into(&mut self.orders[index].status);
                    } else {
                        self.trade_all(index, price);
                    }
                }
                None if (order.buy && price <= order.price)
                    || (!order.buy && price >= order.price) =>
                {
                    self.trade_all(index, order.price);
                }
                None => {}
            }
        }
        Ok(format!(
            "{coin} is at {price}: {}",
            self.announce_since(&before)
        ))
    }

    /// Trades part of a resting order.
    pub fn fill_part(&mut self, order: &str, size: Decimal) -> Result<String, String> {
        let waits = |o: &super::fake::FakeOrder| o.status == "open" && o.trigger.is_none();
        let index = if order == "last" {
            self.orders.iter().rposition(waits)
        } else {
            self.orders
                .iter()
                .position(|o| o.id.to_string() == order && waits(o))
        };
        let index = index.ok_or("no such order is resting")?;
        let (price, left) = {
            let order = &self.orders[index];
            (order.price, order.size - order.filled)
        };
        if size > left {
            return Err(format!("only {left} of it is left"));
        }
        let before = self.before();
        self.trade(index, size, price, false);
        Ok(self.announce_since(&before))
    }

    /// Closes a position with an order of the account's that the application did not send.
    pub fn close_elsewhere(&mut self, coin: &str) -> Result<String, String> {
        let held = self
            .positions
            .get(coin)
            .ok_or_else(|| format!("there is no position in {coin}"))?
            .size;
        let before = self.before();
        let price = self.price_of(coin);
        let index = self.add_foreign_order(coin, held < Decimal::ZERO, held.abs(), price);
        self.trade(index, held.abs(), price, true);
        Ok(self.announce_since(&before))
    }

    /// Changes leverage as the exchange's own site would. Nothing announces it.
    fn set_elsewhere(&mut self, coin: &str, cross: bool, leverage: u32) -> Result<String, String> {
        if !Kind::Perp.owns(coin) || !self.prices.contains_key(coin) {
            return Err(format!("{coin} is not traded on margin here"));
        }
        if cross && self.isolated_only.contains(coin) {
            return Err(format!("{coin} allows isolated margin only"));
        }
        if !(1..=State::max_leverage(coin)).contains(&leverage) {
            return Err(format!("{coin} allows 1 to {}", State::max_leverage(coin)));
        }
        self.leverage.insert(coin.to_owned(), (cross, leverage));
        let mode = if cross { "cross" } else { "isolated" };
        Ok(format!("{coin} is at {leverage}x {mode}"))
    }

    fn describe(&self) -> String {
        let mut lines = vec!["Prices".to_owned()];
        let mut prices: Vec<_> = self.prices.iter().collect();
        prices.sort();
        for (coin, price) in prices {
            let extra = if Kind::Perp.owns(coin) {
                let (cross, leverage) = self.leverage_of(coin);
                format!("  {leverage}x {}", if cross { "cross" } else { "isolated" })
            } else {
                String::new()
            };
            lines.push(format!("  {coin} {price}{extra}"));
        }
        lines.push(format!(
            "Margin account: {} USDC",
            self.equity.unwrap_or_default()
        ));
        let mut wallet: Vec<_> = self.wallet.iter().flatten().collect();
        wallet.sort();
        for (asset, amount) in wallet {
            lines.push(format!("  {asset} {}", amount.normalize()));
        }
        lines.push("Positions".to_owned());
        for (coin, position) in &self.positions {
            lines.push(format!(
                "  {coin} {} from {}",
                position.size, position.entry
            ));
        }
        lines.push("Orders that wait".to_owned());
        for order in self.orders.iter().filter(|o| o.status == "open") {
            let kind = match &order.trigger {
                Some((at, role)) => format!("{role} at {at}"),
                None => format!("limit {}", order.price),
            };
            lines.push(format!(
                "  {} {} {} {} (filled {}) {kind}{}",
                order.id,
                if order.buy { "buy" } else { "sell" },
                order.size,
                order.coin,
                order.filled,
                if order.reduce_only {
                    " reduce only"
                } else {
                    ""
                }
            ));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::credentials;
    use super::super::{Hyperliquid, HyperliquidPerpTestnet, HyperliquidTestnet};
    use super::*;
    use crate::adapter::{Broker, Connection};
    use crate::model::types::{
        ClientOrderId, OrderDraft, OrderKind, OrderSize, OrderStatus, ProductId, Side, TimeInForce,
        TriggerRole,
    };

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn connect(exchange: &HyperliquidExchange, broker: &dyn Broker) -> Box<dyn Connection> {
        broker.connect(&credentials(), &exchange.env()).unwrap()
    }

    fn send(connection: &dyn Connection, n: u8, draft: &OrderDraft) -> String {
        let id = ClientOrderId::new(format!("00000000-0000-4000-8000-0000000000{n:02}"));
        let preview = connection.preview(draft).unwrap();
        assert!(preview.is_acceptable(), "{:?}", preview.problems);
        connection.place(draft, &id).unwrap().order_id.0
    }

    fn market(coin: &str, side: Side, size: &str, reduce_only: bool) -> OrderDraft {
        OrderDraft {
            product: ProductId::new(coin),
            side,
            kind: OrderKind::Market {
                size: OrderSize::Base(d(size)),
            },
            approved: Default::default(),
            reduce_only,
        }
    }

    fn limit(coin: &str, side: Side, size: &str, price: &str) -> OrderDraft {
        OrderDraft {
            kind: OrderKind::Limit {
                base_size: d(size),
                price: d(price),
                tif: TimeInForce::GoodTilCancelled,
                post_only: false,
            },
            ..market(coin, side, size, false)
        }
    }

    fn protect(coin: &str, side: Side, size: &str, price: &str, role: TriggerRole) -> OrderDraft {
        OrderDraft {
            kind: OrderKind::Trigger {
                base_size: d(size),
                trigger_price: d(price),
                role,
            },
            ..market(coin, side, size, true)
        }
    }

    /// The application has one address for every venue, so both networks' venues trade there side
    /// by side, spot and perpetuals.
    #[test]
    fn every_venue_can_be_used_at_the_one_address() {
        let exchange = HyperliquidExchange::start_play();
        let real = connect(&exchange, &Hyperliquid);
        let test = connect(&exchange, &HyperliquidTestnet);
        let perps = connect(&exchange, &HyperliquidPerpTestnet);
        let held = |connection: &dyn Connection, asset: &str| {
            let balances = connection.balances().unwrap();
            balances
                .iter()
                .find(|b| b.asset == asset)
                .map(|b| b.available)
        };
        assert_eq!(held(&*real, "UBTC"), Some(d("0.5")));
        send(&*real, 1, &market(MARKET, Side::Buy, "0.001", false));
        // The fee of a buy comes out of what is bought.
        let after = held(&*real, "UBTC").unwrap();
        assert!(after > d("0.50099") && after < d("0.501"), "{after}");
        assert!(held(&*real, "USDC").unwrap() < d("9910"));
        send(&*test, 2, &market("PURR/USDC", Side::Sell, "200", false));
        assert_eq!(held(&*test, "PURR"), Some(d("4800")));
        send(&*perps, 3, &market("ETH", Side::Buy, "0.01", false));
        assert_eq!(perps.positions().unwrap()[0].product, ProductId::new("ETH"));
        assert!(real.positions().unwrap().is_empty());
        assert_eq!(perps.open_orders().unwrap(), []);
    }

    #[test]
    fn a_moved_price_fires_stops_and_targets_and_fills_what_it_reaches() {
        let exchange = HyperliquidExchange::start_play();
        let perps = connect(&exchange, &HyperliquidPerpTestnet);
        let state = |id: &str| perps.order(&id.into()).unwrap().status;
        send(&*perps, 1, &market("BTC", Side::Buy, "0.002", false));
        let stop = send(
            &*perps,
            2,
            &protect("BTC", Side::Sell, "0.002", "85000", TriggerRole::StopLoss),
        );
        let target = send(
            &*perps,
            3,
            &protect("BTC", Side::Sell, "0.002", "95000", TriggerRole::TakeProfit),
        );
        assert!(exchange.command("price BTC 88000").contains("0 trade"));
        assert_eq!(state(&stop), OrderStatus::Open);
        let position = perps.positions().unwrap().remove(0);
        assert_eq!(position.mark_price, Some(d("88000")));
        assert!(position.unrealized_pnl.unwrap() < Decimal::ZERO);
        assert!(exchange.command("price BTC 84000").contains("1 trade"));
        assert_eq!(state(&stop), OrderStatus::Filled);
        assert_eq!(
            state(&target),
            OrderStatus::Cancelled,
            "nothing left to close"
        );
        assert!(perps.positions().unwrap().is_empty());

        let buy = send(&*perps, 4, &limit("BTC", Side::Buy, "0.002", "80000"));
        exchange.command("fill last 0.0005");
        let half = perps.order(&buy.as_str().into()).unwrap();
        assert_eq!(
            (half.status, half.filled_size),
            (OrderStatus::Open, d("0.0005"))
        );
        exchange.command("price BTC 79990");
        assert_eq!(state(&buy), OrderStatus::Filled);
        assert_eq!(perps.positions().unwrap()[0].size, d("0.002"));
        exchange.command("close BTC");
        assert!(perps.positions().unwrap().is_empty());
        assert!(exchange.command("close BTC").contains("nothing done"));
    }

    #[test]
    fn a_market_with_isolated_margin_only_and_what_is_done_on_the_site() {
        let exchange = HyperliquidExchange::start_play();
        let perps = connect(&exchange, &HyperliquidPerpTestnet);
        let sol = ProductId::new(ISOLATED_MARKET);
        let margin = perps.market_margin(&sol).unwrap();
        assert_eq!((margin.modes.len(), margin.max_leverage), (1, 10));
        assert!(margin.terms.leverage <= 10);
        assert!(
            exchange
                .command("leverage SOL cross 5")
                .contains("nothing done")
        );
        assert!(
            exchange
                .command("leverage SOL isolated 11")
                .contains("nothing done")
        );
        exchange.command("leverage SOL isolated 3");
        assert_eq!(perps.market_margin(&sol).unwrap().terms.leverage, 3);
        send(
            &*perps,
            1,
            &market(ISOLATED_MARKET, Side::Sell, "0.5", false),
        );
        exchange.command("liquidate SOL");
        assert!(perps.positions().unwrap().is_empty());

        // An answer that is lost, of an order and of a change of leverage alike.
        exchange.command("lose answer");
        let order = market("BTC", Side::Buy, "0.001", false);
        let id = ClientOrderId::new("00000000-0000-4000-8000-0000000000aa");
        assert!(perps.place(&order, &id).is_err());
        assert!(perps.find_by_client_id(&id, 0).unwrap().is_some());
        assert!(exchange.command("nonsense").contains("price MARKET"));
        assert!(exchange.command("state").contains("BTC 0.001"));
    }
}
