//! Reading an account's orders and trades, for the spot venue and the perpetuals venue alike.
//!
//! Hyperliquid lists an account's spot orders and its perpetuals together. Each venue shows its
//! own kind and leaves the other out, so no order appears twice and none is offered to be
//! cancelled where it does not belong.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::api::{Api, unreadable};
use super::ledger::Ledger;
use super::mapping::{Kind, live_fill, live_order, wire_client_id};
use super::orders::ORDER_LIVES_MS;
use super::wallet::Address;
use super::wire::{BookDto, FeesDto, FillDto, OrderDto, OrderStateDto, OrderStatusDto};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::{FillFilter, HistoryFilter, Page};
use crate::model::pending::PendingSubmission;
use crate::model::types::{
    ActsOn, ClientOrderId, LiveFill, LiveOrder, OrderId, OrderSize, OrderStatus, OrderType,
    ProductId,
};
use crate::submit::EXPIRED_MARGIN_MS;

/// The most rows Hyperliquid puts in one list of orders or trades.
const FULL_LIST: usize = 2_000;
const DEFAULT_PAGE: u32 = 100;
const MAX_PAGE: u32 = 500;
/// How long after an order's end the lists are read for one that a lookup by id does not find.
/// Shorter than [`EXPIRED_MARGIN_MS`], so they always were by the time "not there" is believed.
const DEEP_AFTER_MS: i64 = EXPIRED_MARGIN_MS - 15_000;
/// How much earlier than an order's signing its trades and states are looked for.
const EARLIER_MS: i64 = 60_000;
/// The same where only this computer's clock says when it was sent, and that may have been set.
const MUCH_EARLIER_MS: i64 = 24 * 60 * 60 * 1000;
/// How many full lists of trades a lookup goes through before it gives no answer.
const MAX_TRADE_PAGES: usize = 5;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The assets of a market: what is traded and what it is priced in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Assets {
    pub base: String,
    pub quote: String,
}

/// When an order that is looked for was sent, on the exchange's clock.
#[derive(Clone, Copy, Debug)]
pub struct Sent {
    /// No earlier than this.
    since: i64,
    /// Whether the exchange has had to refuse it for a while by now, so that a list without it says
    /// something. Before that the caller does not take "not there" for an answer, and the lists
    /// are dear.
    is_over: bool,
}

pub struct Account {
    pub api: Arc<Api>,
    pub address: Address,
    pub kind: Kind,
    pub ledger: Mutex<Ledger>,
    assets: Mutex<HashMap<String, Assets>>,
}

fn no_such_order() -> BrokerError {
    BrokerError::new(ErrorKind::NotFound, "Hyperliquid has no such order here.")
}

/// An order's number, from the id this adapter gave it.
pub fn number(id: &OrderId) -> Option<u64> {
    id.as_str()
        .parse()
        .ok()
        .filter(|n: &u64| n.to_string() == id.as_str())
}

/// Where a page ended: the time and id of its last row. Rows of one millisecond are told apart by
/// their id.
fn marker(cursor: Option<&str>, list: &str) -> Result<Option<(i64, String)>> {
    let Some(text) = cursor.filter(|c| !c.is_empty()) else {
        return Ok(None);
    };
    text.split_once('/')
        .and_then(|(time, id)| Some((time.parse().ok()?, id.to_owned())))
        .map(Some)
        .ok_or_else(|| {
            BrokerError::invalid(format!(
                "That page marker does not belong to this list of {list}."
            ))
        })
}

/// One page of `rows`, which are newest first, after `marker`.
fn page<T>(
    rows: impl Iterator<Item = T>,
    key: impl Fn(&T) -> (i64, String),
    marker: Option<&(i64, String)>,
    limit: u32,
) -> Page<T> {
    let limit = match limit {
        0 => DEFAULT_PAGE,
        n => n.min(MAX_PAGE),
    } as usize;
    let mut items: Vec<T> = rows
        .filter(|row| marker.is_none_or(|marker| key(row) < *marker))
        .take(limit + 1)
        .collect();
    let more = items.len() > limit;
    items.truncate(limit);
    let next_cursor = items.last().filter(|_| more).map(|row| {
        let (time, id) = key(row);
        format!("{time}/{id}")
    });
    Page { items, next_cursor }
}

impl Account {
    pub fn new(api: Arc<Api>, address: Address, kind: Kind) -> Self {
        Self {
            api,
            address,
            kind,
            ledger: Mutex::default(),
            assets: Mutex::default(),
        }
    }

    /// Notes the assets of every market, which the fees of trades are read with.
    pub fn set_assets(&self, assets: impl IntoIterator<Item = (String, Assets)>) {
        lock(&self.assets).extend(assets);
    }

    pub fn request(&self, kind: &str) -> Value {
        json!({"type": kind, "user": self.address.to_string()})
    }

    /// The best prices of a market that is known to be listed.
    pub fn book(&self, id: &ProductId) -> Result<BookDto> {
        let book: BookDto = self.api.info(
            &json!({"type": "l2Book", "coin": id.as_str()}),
            "the prices",
        )?;
        if book.coin != id.as_str() || book.levels.len() != 2 {
            return Err(unreadable("the prices"));
        }
        Ok(book)
    }

    /// An order as the rest of the crate sees it, remembered on the way.
    fn live(&self, state: &OrderStateDto) -> Result<LiveOrder> {
        let order = live_order(&state.order, &state.status, state.status_timestamp)
            .ok_or_else(|| unreadable("an order"))?;
        let mut ledger = lock(&self.ledger);
        ledger.remember(state);
        Ok(ledger.complete(order))
    }

    /// The open orders of one perpetuals exchange (`""` for Hyperliquid's own, whose list holds
    /// the spot orders too). One that cannot be read fails the list: left out, it would look
    /// cancelled.
    pub fn open_orders(&self, dex: &str) -> Result<Vec<LiveOrder>> {
        let mut request = self.request("frontendOpenOrders");
        if !dex.is_empty() {
            request["dex"] = json!(dex);
        }
        let rows: Vec<OrderDto> = self.api.info(&request, "the open orders")?;
        rows.into_iter()
            .filter(|order| self.kind.owns(&order.coin))
            .map(|order| {
                self.live(&OrderStateDto {
                    status: "open".to_owned(),
                    status_timestamp: order.timestamp,
                    order,
                })
            })
            .collect()
    }

    /// An order by its number, or by its client id in Hyperliquid's form.
    fn state(&self, id: &Value) -> Result<Option<OrderStateDto>> {
        let mut request = self.request("orderStatus");
        request["oid"] = id.clone();
        let answer: OrderStatusDto = self.api.info(&request, "the order")?;
        match (answer.status.as_str(), answer.order) {
            ("order", Some(state)) => Ok(Some(state)),
            ("unknownOid", _) => Ok(None),
            // Anything else is no answer, and must not pass for "there is no such order".
            _ => Err(unreadable("the order")),
        }
    }

    fn state_of(&self, id: &OrderId) -> Result<OrderStateDto> {
        let number = number(id).ok_or_else(no_such_order)?;
        self.state(&json!(number))?
            .filter(|state| self.kind.owns(&state.order.coin))
            .ok_or_else(no_such_order)
    }

    pub fn order(&self, id: &OrderId) -> Result<LiveOrder> {
        self.live(&self.state_of(id)?)
    }

    /// The market of an order: remembered, or read.
    pub fn coin_of(&self, id: &OrderId) -> Result<String> {
        let known = number(id)
            .and_then(|n| lock(&self.ledger).order(n).cloned())
            .filter(|state| self.kind.owns(&state.order.coin));
        let state = match known {
            Some(state) => state,
            None => {
                let state = self.state_of(id)?;
                lock(&self.ledger).remember(&state);
                state
            }
        };
        Ok(state.order.coin)
    }

    /// When a recorded order was sent. Its own end says so, whatever this computer's clock did.
    pub fn sent(&self, entry: &PendingSubmission, since_ms: i64) -> Result<Sent> {
        match entry.expires_ms {
            Some(expires) => Ok(Sent {
                since: expires.saturating_sub(ORDER_LIVES_MS + EARLIER_MS),
                is_over: self.api.server_now_ms()? >= expires.saturating_add(DEEP_AFTER_MS),
            }),
            None => self.sent_about(since_ms),
        }
    }

    /// The same for an order of which only this computer's time is known.
    pub fn sent_about(&self, since_ms: i64) -> Result<Sent> {
        let since = self.api.as_server_ms(since_ms)?;
        Ok(Sent {
            since: since.saturating_sub(MUCH_EARLIER_MS),
            is_over: true,
        })
    }

    /// The order sent under `client_id` in a market of one of `dexes`, `size` being what was asked for
    /// where that is known.
    ///
    /// The exchange remembers an account's newest 2,000 orders, for a very active one that is
    /// minutes, and an order pushed out is unknown under its number as well. So "not there" is said
    /// only when nothing of the order can be live or have traded: it is past the time at which
    /// the exchange must refuse it, it is not among the open orders, and either the past orders reach
    /// back to before it was sent or no trade since then carries its id.
    pub fn find(
        &self,
        client_id: &ClientOrderId,
        dexes: &[&str],
        size: Option<Decimal>,
        sent: Sent,
    ) -> Result<Option<LiveOrder>> {
        // An id that is not one of ours was never sent.
        let Some(cloid) = wire_client_id(client_id.as_str()) else {
            return Ok(None);
        };
        if let Some(state) = self.state(&json!(cloid))? {
            return self.live(&state).map(Some);
        }
        if !sent.is_over {
            return Ok(None);
        }
        let since = sent.since;
        let ours = client_id.as_str().to_ascii_lowercase();
        for dex in dexes {
            let mut open = self.open_orders(dex)?.into_iter();
            if let Some(order) =
                open.find(|order| order.client_id.as_ref().is_some_and(|id| id.0 == ours))
            {
                return Ok(Some(order));
            }
        }
        let past = self.past_states()?;
        let own = past
            .iter()
            .filter(|state| state.order.cloid.as_deref() == Some(cloid.as_str()))
            .max_by_key(|state| (state.status_timestamp, state.status != "open"));
        if let Some(state) = own {
            return self.live(state).map(Some);
        }
        // Rows leave the list by when their state changed, not by when the order was made.
        let reaches_back =
            past.len() < FULL_LIST || past.iter().any(|state| state.status_timestamp <= since);
        if reaches_back {
            return Ok(None);
        }
        self.find_by_trades(client_id, &cloid, size, since)
    }

    /// Looks for an order among the account's trades since `since`. One that is not open and is in
    /// none of them did nothing.
    fn find_by_trades(
        &self,
        client_id: &ClientOrderId,
        cloid: &str,
        size: Option<Decimal>,
        since: i64,
    ) -> Result<Option<LiveOrder>> {
        let mut start = since;
        let mut own: Vec<FillDto> = Vec::new();
        for _ in 0..MAX_TRADE_PAGES {
            let rows = self.fills_since(start)?;
            let full = rows.len() >= FULL_LIST;
            let last = rows.iter().map(|row| row.time).max().unwrap_or(start);
            own.extend(
                rows.into_iter()
                    .filter(|row| row.cloid.as_deref() == Some(cloid)),
            );
            if !full {
                own.dedup_by_key(|row| (row.time, row.tid, row.oid));
                return self.order_of_trades(client_id, size, &own);
            }
            // A full page ends inside a millisecond that the next one starts with. One that is all
            // one millisecond can never be got past.
            if last <= start {
                break;
            }
            start = last;
        }
        Err(BrokerError::new(
            ErrorKind::Transient,
            "This account trades too much to say yet what became of this order.",
        ))
    }

    /// The order these trades belong to, which the exchange itself has forgotten.
    fn order_of_trades(
        &self,
        client_id: &ClientOrderId,
        size: Option<Decimal>,
        rows: &[FillDto],
    ) -> Result<Option<LiveOrder>> {
        let fills = self.read_fills(rows)?;
        let (Some(first), Some(last)) = (fills.first(), fills.last()) else {
            return Ok(None);
        };
        let mut order = LiveOrder {
            id: first.order_id.clone(),
            client_id: Some(client_id.clone()),
            product: first.product.clone(),
            side: first.side,
            // The trades do not say what kind of order it was.
            order_type: OrderType::Other,
            status: OrderStatus::Filled,
            tif: None,
            size: size.map(OrderSize::Base),
            limit_price: None,
            stop_price: None,
            stop_direction: None,
            post_only: false,
            filled_size: Decimal::ZERO,
            filled_value: Decimal::ZERO,
            average_price: None,
            fees: Decimal::ZERO,
            created_ms: Some(first.time_ms),
            updated_ms: Some(last.time_ms),
            reason: None,
            // Nor whether it could open a position.
            acts_on: ActsOn::NotStated,
            stop_triggered: false,
        };
        let mut ledger = lock(&self.ledger);
        ledger.add_fills(fills);
        order.filled_size = ledger.traded(&order.id).normalize();
        if size.is_some_and(|size| order.filled_size < size) {
            // It is not open, so what did not trade is gone.
            order.status = OrderStatus::Cancelled;
        }
        Ok(Some(ledger.complete(order)))
    }

    /// The newest 2,000 entries of the list of past orders. An order can be in it more than once,
    /// for each state it went through.
    fn past_states(&self) -> Result<Vec<OrderStateDto>> {
        self.api
            .info(&self.request("historicalOrders"), "the past orders")
    }

    /// Finished orders, newest first, as far back as Hyperliquid lists them.
    pub fn history(&self, filter: &HistoryFilter, cursor: Option<&str>) -> Result<Page<LiveOrder>> {
        let marker = marker(cursor, "orders")?;
        let mut last: HashMap<u64, OrderStateDto> = HashMap::new();
        for state in self.past_states()? {
            if !self.kind.owns(&state.order.coin) {
                continue;
            }
            let newer = last.get(&state.order.oid).is_none_or(|held| {
                (state.status_timestamp, state.status != "open")
                    > (held.status_timestamp, held.status != "open")
            });
            if newer {
                last.insert(state.order.oid, state);
            }
        }
        let mut orders = Vec::with_capacity(last.len());
        for state in last.values() {
            orders.push(self.live(state)?);
        }
        let within = |order: &LiveOrder| {
            let time = order.created_ms.unwrap_or(0);
            order.status.is_terminal()
                && (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                && filter.product.as_ref().is_none_or(|p| p == &order.product)
                && filter.start_ms.is_none_or(|start| time >= start)
                && filter.end_ms.is_none_or(|end| time <= end)
        };
        orders.retain(within);
        let key = |order: &LiveOrder| (order.created_ms.unwrap_or(0), order.id.0.clone());
        orders.sort_by_key(|order| std::cmp::Reverse(key(order)));
        Ok(page(orders.into_iter(), key, marker.as_ref(), filter.limit))
    }

    fn read_fills(&self, rows: &[FillDto]) -> Result<Vec<LiveFill>> {
        let assets = lock(&self.assets);
        rows.iter()
            .filter(|row| self.kind.owns(&row.coin))
            .map(|row| {
                let known = assets.get(&row.coin);
                live_fill(
                    row,
                    &self.address,
                    known.map(|a| a.base.as_str()),
                    known.map(|a| a.quote.as_str()),
                )
                .ok_or_else(|| unreadable("a trade"))
            })
            .collect()
    }

    /// The oldest 2,000 trades from `start` on, oldest first.
    fn fills_since(&self, start: i64) -> Result<Vec<FillDto>> {
        let mut request = self.request("userFillsByTime");
        request["startTime"] = json!(start);
        self.api.info(&request, "the trades")
    }

    /// Reads the trades that are new since the last read, or the newest 2,000 the first time.
    fn refresh_fills(&self) -> Result<()> {
        let since = lock(&self.ledger).read_to_ms();
        let news: Option<Vec<FillDto>> = match since {
            Some(since) => {
                let rows = self.fills_since(since)?;
                // A full answer starts at `since` and stops short of now: the newest are not in it.
                (rows.len() < FULL_LIST).then_some(rows)
            }
            None => None,
        };
        let rows = match news {
            Some(rows) => rows,
            None => self.api.info(&self.request("userFills"), "the trades")?,
        };
        let fills = self.read_fills(&rows)?;
        let newest = rows.iter().map(|row| row.time).max();
        let mut ledger = lock(&self.ledger);
        ledger.add_fills(fills);
        ledger.set_read_to(newest.unwrap_or(0));
        Ok(())
    }

    /// Trades, newest first: the newest 2,000 of the account's when it connected, and all since.
    pub fn fills(&self, filter: &FillFilter, cursor: Option<&str>) -> Result<Page<LiveFill>> {
        let marker = marker(cursor, "trades")?;
        if marker.is_none() {
            self.refresh_fills()?;
        }
        let ledger = lock(&self.ledger);
        let rows = ledger.newest_first().filter(|fill| {
            filter.product.as_ref().is_none_or(|p| p == &fill.product)
                && filter.order.as_ref().is_none_or(|o| o == &fill.order_id)
                && filter.start_ms.is_none_or(|start| fill.time_ms >= start)
                && filter.end_ms.is_none_or(|end| fill.time_ms <= end)
        });
        Ok(page(
            rows.cloned(),
            |fill| (fill.time_ms, fill.id.clone()),
            marker.as_ref(),
            filter.limit,
        ))
    }

    pub fn fees(&self) -> Result<FeesDto> {
        self.api.info(&self.request("userFees"), "the fee schedule")
    }

    /// The orders of one message of the stream. It does not say what kind of order each is, so an
    /// order not seen before is read once; the rest is remembered.
    pub fn streamed_orders(&self, rows: Vec<OrderStateDto>) -> Result<Vec<LiveOrder>> {
        rows.into_iter()
            .filter(|state| self.kind.owns(&state.order.coin))
            .map(|mut state| {
                let known = lock(&self.ledger).order(state.order.oid).cloned();
                let whole = match known {
                    Some(known) => Some(known),
                    None => self.state(&json!(state.order.oid))?,
                };
                // Not to be read yet: better read everything again than show the wrong kind.
                let whole = whole.ok_or_else(|| unreadable("an order"))?;
                state.order = OrderDto {
                    sz: state.order.sz,
                    limit_px: state.order.limit_px,
                    ..whole.order
                };
                self.live(&state)
            })
            .collect()
    }

    /// Remembers trades without looking at their orders. One that cannot be read is left to the next
    /// read of the list, which says so.
    pub fn note_fills(&self, rows: &[FillDto]) {
        if let Ok(fills) = self.read_fills(rows) {
            lock(&self.ledger).add_fills(fills);
        }
    }

    /// The trades of one message of the stream. Answers the orders they belong to, as they stand
    /// now: a resting order that trades in part has no message of its own, and one that ended was
    /// told of before its trades, without a price.
    pub fn streamed_fills(&self, rows: &[FillDto]) -> Result<Vec<LiveOrder>> {
        let fills = self.read_fills(rows)?;
        let touched: BTreeSet<OrderId> = fills.iter().map(|f| f.order_id.clone()).collect();
        let news = lock(&self.ledger).add_fills(fills);
        let mut orders = Vec::with_capacity(touched.len());
        for id in touched {
            let held = {
                let ledger = lock(&self.ledger);
                number(&id)
                    .and_then(|number| ledger.order(number))
                    .and_then(|state| {
                        live_order(&state.order, &state.status, state.status_timestamp)
                    })
                    .map(|order| ledger.complete(order))
            };
            let current = held.filter(|order| {
                let traded = lock(&self.ledger).traded(&id);
                order.filled_size >= traded && (order.status.is_terminal() || !news.contains(&id))
            });
            orders.push(match current {
                Some(order) => order,
                // A trade it does not show yet, or an order never seen: read it.
                None => self.order(&id)?,
            });
        }
        Ok(orders)
    }
}
