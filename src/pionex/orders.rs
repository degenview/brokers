//! Order operations on a Pionex connection: preview, place, cancel, and reading orders and fills.
//!
//! An order's id here is `BTC_USDT:1234567890` (see [`super::mapping::compound_id`]). Pionex lists
//! open orders, past orders and trades one market at a time, so a list of everything asks the
//! markets the account is known to use (see [`super::memory`]).
//!
//! Pionex has no call that changes an order and none that checks one without placing it.

use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::BTreeSet;

use super::api::{self, is_unknown_market};
use super::connection::{PionexConnection, lock, unreadable};
use super::mapping::{
    compound_id, fill_from, is_client_id, live_order, order_body, size_issue, split_id,
    split_symbol,
};
use super::wire::{FillDto, OrderDto, list_of, parse_ms, read_rows, scalar};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::{
    CancelOutcome, CancelResult, FillFilter, HistoryFilter, OrderPreview, Page, PlacedOrder,
    Problem,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    ProductId, Side,
};
use crate::paging::{self, Frontier, Listed, MarketRead};

/// The most orders Pionex lists in one answer, and the most trades.
const MAX_ORDERS: usize = 200;
const MAX_FILLS: usize = 100;
const DEFAULT_PAGE: usize = 50;
/// How many markets are asked at a time: each costs a weight of 5, a second of this adapter's pace,
/// and an order or a cancel waits until a list is read. The others follow in the next rounds.
const OPEN_AT_ONCE: usize = 3;
const FILLS_AT_ONCE: usize = 3;
/// The markets of a page of past orders, which only the user asks for.
const MAX_PAST_MARKETS: usize = 4;
/// Ends the markets in the cursor of a list of several.
const CURSOR_MARKETS: char = '|';
/// How many markets are searched per round for a buy that froze money and is in no market known.
const SEARCH_MARKETS: usize = 2;
/// The most pages of one market a lookup by client id reads before it says it could not tell.
const LOOKUP_PAGES: usize = 10;
/// How far before an order's own time a lookup by client id starts, in milliseconds.
const LOOKBACK_MS: i64 = 120_000;
/// A cursor through the trades of one order: the trade to continue before.
const FILL_CURSOR: &str = "id:";

fn page_size(asked: u32, most: usize) -> usize {
    match asked as usize {
        0 => DEFAULT_PAGE,
        asked => asked,
    }
    .clamp(1, most)
}

/// A window's `end` is not inclusive: the first page starts just before it.
fn first_page(cursor: Option<&str>, end_ms: Option<i64>) -> Result<Option<Frontier>> {
    match cursor.filter(|cursor| !cursor.is_empty()) {
        Some(cursor) => Frontier::parse(cursor).map(Some).ok_or_else(foreign_cursor),
        None => Ok(end_ms.map(|end| Frontier {
            ts: end.saturating_sub(1),
            seen: BTreeSet::new(),
        })),
    }
}

fn foreign_cursor() -> BrokerError {
    BrokerError::invalid("That page marker does not belong to this list.")
}

fn cursor_of(product: Option<&ProductId>, markets: &[String], next: &Frontier) -> String {
    match product {
        Some(_) => next.cursor(),
        None => format!("{}{CURSOR_MARKETS}{}", markets.join(","), next.cursor()),
    }
}

impl PionexConnection {
    fn read_order(&self, dto: &OrderDto) -> Option<LiveOrder> {
        let mut memory = lock(&self.memory);
        let step = memory.rules(&dto.symbol).map(|rules| rules.base_step);
        let order = live_order(dto, step)?;
        memory.note_order(&order);
        Some(order)
    }

    /// Pionex cannot check an order without placing it, so a preview is the figures worked out here
    /// from the best prices, checked against what the account holds. Pionex states no fee rates, so
    /// no fee and no total are given.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        // An order that cannot be made at all is said so now, not when it is sent.
        order_body(draft, "preview")?;
        let rules = lock(&self.memory).rules(draft.product.as_str()).cloned();
        let mut preview = OrderPreview::default();
        if let Some(text) = rules.as_ref().and_then(|rules| size_issue(draft, rules)) {
            preview.problems.push(Problem { code: None, text });
        }
        let quote = Connection::quote(self, &draft.product).unwrap_or_default();
        let reference = match draft.side {
            Side::Buy => quote.ask,
            Side::Sell => quote.bid,
        };
        let price = draft.working_price().or(reference);
        (preview.base_size, preview.quote_size) = match (&draft.kind, price) {
            (
                OrderKind::Market {
                    size: OrderSize::Quote(amount),
                },
                price,
            ) => (price.and_then(|p| amount.checked_div(p)), Some(*amount)),
            (_, price) => {
                let base = draft.base_size();
                (base, base.zip(price).and_then(|(b, p)| b.checked_mul(p)))
            }
        };
        preview.best_bid = quote.bid;
        preview.best_ask = quote.ask;
        preview.estimated_average_price = price;

        if let Some(rules) = &rules {
            let (coin, needed) = match draft.side {
                Side::Buy => (&rules.quote, preview.quote_size),
                Side::Sell => (&rules.base, preview.base_size),
            };
            if let Some(needed) = needed
                && let Ok(balances) = Connection::balances(self)
            {
                let free = balances
                    .iter()
                    .find(|balance| &balance.asset == coin)
                    .map_or(Decimal::ZERO, |balance| balance.available);
                if free < needed {
                    preview.problems.push(Problem {
                        code: Some("INSUFFICIENT_BALANCE".to_owned()),
                        text: format!(
                            "The trading account has {} {coin} available, less than the {} this order needs.",
                            free.normalize(),
                            needed.round_dp(8).normalize()
                        ),
                    });
                }
            }
            // Which price Pionex measures against is not stated, so this is no refusal.
            let bound = match draft.side {
                Side::Buy => rules.buy_ceiling,
                Side::Sell => rules.sell_floor,
            };
            if let OrderKind::Limit { price, .. } = &draft.kind
                && let Some(bound) = bound
                && let Some(limit) = reference.and_then(|r| r.checked_mul(bound))
                && match draft.side {
                    Side::Buy => *price > limit,
                    Side::Sell => *price < limit,
                }
            {
                preview.warnings.push(format!(
                    "Pionex may refuse this price: it allows {} {} times the market's price.",
                    match draft.side {
                        Side::Buy => "buys up to",
                        Side::Sell => "sales down to",
                    },
                    bound.normalize()
                ));
            }
        }
        if matches!(draft.kind, OrderKind::Market { .. }) && price.is_some() {
            preview.warnings.push(
                "A market order fills at the price the market has when it reaches it. The figures here use the best price in the order book now."
                    .to_owned(),
            );
        }
        preview.warnings.push(
            "Pionex does not state its fee before an order is placed, so the fee is not included."
                .to_owned(),
        );
        Ok(preview)
    }

    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        // Nothing is sent under an id Pionex would refuse or that could not be looked up again.
        if !is_client_id(client_id.as_str()) {
            return Err(BrokerError::invalid(
                "This order's id is not one Pionex accepts. Nothing was sent.",
            ));
        }
        let body = order_body(draft, client_id.as_str())?;
        let issue = lock(&self.memory)
            .rules(draft.product.as_str())
            .and_then(|rules| size_issue(draft, rules));
        if let Some(issue) = issue {
            return Err(BrokerError::invalid(format!("{issue} Nothing was sent.")));
        }
        // The market is one the account uses from here on, whatever becomes of the request.
        lock(&self.memory).saw_order_in(draft.product.as_str(), self.api.server_now_ms());
        let answer = self.api.write("POST", api::ORDER, &body)?;
        let number = answer.get("orderId").map(scalar).unwrap_or_default();
        let id = compound_id(draft.product.as_str(), &number);
        // Pionex answered "accepted"; a reply without the order's number still means it may have
        // acted.
        if split_id(&id).is_none() {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Pionex accepted the order but did not say which one. It must be looked up.",
            ));
        }
        Ok(PlacedOrder {
            order_id: OrderId::new(id),
            product: draft.product.clone(),
            side: draft.side,
        })
    }

    pub(super) fn do_cancel(&self, orders: &[OrderId]) -> Result<Vec<CancelResult>> {
        let mut results: Vec<CancelResult> = Vec::with_capacity(orders.len());
        let mut stopped = false;
        for id in orders {
            let outcome = if stopped {
                CancelOutcome::Rejected(
                    "Not sent: an earlier cancel failed, so this one was not tried.".to_owned(),
                )
            } else {
                match self.cancel_one(id) {
                    Ok(outcome) => outcome,
                    // Nothing was done yet: the whole request failed.
                    Err(error) if results.is_empty() => return Err(error),
                    // Earlier cancels were sent and answered: their results stand.
                    Err(error) => {
                        stopped = true;
                        CancelOutcome::Rejected(error.to_string())
                    }
                }
            };
            results.push(CancelResult {
                order_id: id.clone(),
                outcome,
            });
        }
        Ok(results)
    }

    /// One cancel. An `Err` means the request as a whole cannot go on (the key, the rate limit);
    /// what became of this one order is an `Ok`.
    fn cancel_one(&self, id: &OrderId) -> Result<CancelOutcome> {
        let Some((market, number)) = split_id(id.as_str()) else {
            return Ok(CancelOutcome::Rejected(
                "This is not an order that Pionex listed.".to_owned(),
            ));
        };
        let body = json!({"symbol": market, "orderId": number});
        match self.api.write("DELETE", api::ORDER, &body) {
            // Accepted is not cancelled: the order's own state says when it is.
            Ok(_) => Ok(CancelOutcome::Requested),
            Err(error) => match error.kind {
                // Reading the order says which it was: finished, or refused for another reason.
                ErrorKind::NotFound | ErrorKind::Rejected | ErrorKind::Invalid => {
                    Ok(self.why_not_open(id, &error))
                }
                ErrorKind::OutcomeUnknown => Ok(CancelOutcome::Unknown(error.to_string())),
                _ => Err(error),
            },
        }
    }

    fn why_not_open(&self, id: &OrderId, refusal: &BrokerError) -> CancelOutcome {
        match self.do_order(id) {
            Ok(order) => match order.status {
                OrderStatus::Filled => CancelOutcome::AlreadyFilled,
                OrderStatus::Cancelled => CancelOutcome::NotFound,
                _ => CancelOutcome::Rejected(refusal.to_string()),
            },
            Err(error) if error.kind == ErrorKind::NotFound => CancelOutcome::NotFound,
            Err(_) => CancelOutcome::Rejected(refusal.to_string()),
        }
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let Some((_, number)) = split_id(id.as_str()) else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that Pionex listed.",
            ));
        };
        let number = number.to_string();
        let data = self
            .api
            .read(api::ORDER, &[("orderId", &number)])
            .inspect_err(|error| {
                if error.kind == ErrorKind::NotFound {
                    lock(&self.memory).drop_order(id);
                }
            })?;
        serde_json::from_value(data)
            .ok()
            .and_then(|dto| self.read_order(&dto))
            // An answer about another order proves nothing about this one.
            .filter(|order| order.id == *id)
            .ok_or_else(|| unreadable("an order"))
    }

    /// Reads the open orders of one market into the memory. A market Pionex no longer has holds none.
    fn read_open_in(&self, market: &str) -> Result<()> {
        let data = match self.api.read(api::OPEN_ORDERS, &[("symbol", market)]) {
            Ok(data) => data,
            Err(error) if is_unknown_market(&error) => {
                lock(&self.memory).forget(market);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let rows = list_of(&data, "orders").ok_or_else(|| unreadable("the open orders"))?;
        lock(&self.memory).replace_open(market);
        for dto in read_rows::<OrderDto>(rows) {
            self.read_order(&dto);
        }
        Ok(())
    }

    /// The orders that may still trade, in the markets the account is known to use. Each call reads
    /// a few of those markets, and the orders of the rest are as last seen (see [`super::memory`]).
    /// Once all were read and a quote coin is frozen for buys that none of them holds, the busiest
    /// other markets are searched as well.
    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let asked = {
            let memory = lock(&self.memory);
            // A search takes a part of each round.
            memory.next_to_ask(OPEN_AT_ONCE - usize::from(memory.is_searching()))
        };
        for market in &asked {
            self.read_open_in(market)?;
        }
        let (more, unexplained) = {
            let memory = lock(&self.memory);
            (memory.more_to_ask(), memory.unexplained())
        };
        if unexplained.is_none() {
            lock(&self.memory).end_search();
        }
        if let Some((quote, amount)) = unexplained.filter(|_| !more) {
            if lock(&self.memory).search_is_new(&quote, amount) {
                let turnover = self.turnover(&quote);
                lock(&self.memory).start_search(&quote, amount, &turnover);
            }
            let next = lock(&self.memory).next_to_search(SEARCH_MARKETS, &asked);
            for market in next {
                self.read_open_in(&market)?;
                lock(&self.memory).searched(&market);
            }
        }
        let mut memory = lock(&self.memory);
        memory.end_round();
        Ok(memory.open_orders())
    }

    /// The order placed under `client_id`: asked for by that id and, when Pionex says there is none
    /// and the market is known, looked for in the market's orders back to before it was made.
    ///
    /// Only a *conclusive* miss is `None`, because it lets the caller record "not placed" and send
    /// the order again. A list that could not be read, or not far enough back, is an error.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        product: Option<&ProductId>,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let wanted = client_id.as_str();
        // Never sent under such an id.
        if !is_client_id(wanted) {
            return Ok(None);
        }
        match self
            .api
            .read(api::ORDER_BY_CLIENT_ID, &[("clientOrderId", wanted)])
        {
            Ok(data) => {
                let dto: OrderDto =
                    serde_json::from_value(data).map_err(|_| unreadable("an order"))?;
                if dto.client_order_id != wanted {
                    return Err(unreadable("an order"));
                }
                return self
                    .read_order(&dto)
                    .map(Some)
                    .ok_or_else(|| unreadable("an order"));
            }
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let markets = match product {
            Some(product) => vec![product.as_str().to_owned()],
            None => lock(&self.memory).order_markets(MAX_PAST_MARKETS),
        };
        let start = self
            .api
            .server_time_of(since_ms)
            .saturating_sub(LOOKBACK_MS)
            .max(0);
        for market in &markets {
            if let Some(order) = self.find_in_history(wanted, market, start)? {
                return Ok(Some(order));
            }
        }
        Ok(None)
    }

    /// The rows of one market's orders, open and closed, newest first. Every refusal is an error: a
    /// lookup must not take one for "no such order".
    fn order_rows(
        &self,
        market: &str,
        limit: usize,
        start: Option<i64>,
        end: Option<i64>,
    ) -> Result<Vec<Value>> {
        let limit = limit.to_string();
        let (start, end) = (start.map(|t| t.to_string()), end.map(|t| t.to_string()));
        let mut query = vec![("symbol", market), ("limit", limit.as_str())];
        query.extend(start.as_deref().map(|start| ("startTime", start)));
        query.extend(end.as_deref().map(|end| ("endTime", end)));
        let data = self.api.read(api::ALL_ORDERS, &query)?;
        list_of(&data, "orders")
            .cloned()
            .ok_or_else(|| unreadable("the orders"))
    }

    fn find_in_history(&self, wanted: &str, market: &str, start: i64) -> Result<Option<LiveOrder>> {
        let mut end: Option<i64> = None;
        for _ in 0..LOOKUP_PAGES {
            let rows = self.order_rows(market, MAX_ORDERS, Some(start), end)?;
            let mut oldest: Option<i64> = None;
            for row in &rows {
                // Nothing may be skipped past in a search whose "not here" is acted on.
                let dto: OrderDto =
                    serde_json::from_value(row.clone()).map_err(|_| unreadable("an order"))?;
                if dto.client_order_id == wanted {
                    return self
                        .read_order(&dto)
                        .map(Some)
                        .ok_or_else(|| unreadable("an order"));
                }
                let created = parse_ms(&dto.create_time).ok_or_else(|| unreadable("an order"))?;
                oldest = Some(oldest.map_or(created, |oldest| oldest.min(created)));
            }
            if rows.len() < MAX_ORDERS {
                return Ok(None);
            }
            // One past the oldest row, so that rows sharing its millisecond are listed whether or
            // not `endTime` includes its limit. A page that goes no further back is no progress.
            let next = oldest.map(|oldest| oldest.saturating_add(1));
            if next.is_none() || (end.is_some() && next >= end) {
                break;
            }
            end = next;
        }
        Err(BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Pionex lists too many orders in this market to look through them all. This order could not be confirmed.",
        ))
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let limit = page_size(filter.limit, MAX_ORDERS);
        let (markets, cursor) =
            self.past_markets(filter.product.as_ref(), cursor, MAX_PAST_MARKETS)?;
        let start = filter.start_ms.filter(|start| *start > 0);
        let frontier = first_page(cursor, filter.end_ms)?;
        let (rows, next) = paging::page(frontier.as_ref(), limit, MAX_ORDERS, |from, size| {
            markets
                .iter()
                .map(|market| {
                    let end = from.map(Frontier::end_param);
                    let rows = match self.order_rows(market, size, start, end) {
                        Ok(rows) => rows,
                        Err(error) if is_unknown_market(&error) => {
                            lock(&self.memory).forget(market);
                            Vec::new()
                        }
                        Err(error) => return Err(error),
                    };
                    let dtos: Vec<OrderDto> = read_rows(&rows);
                    let oldest = dtos
                        .iter()
                        .filter_map(|dto| parse_ms(&dto.create_time))
                        .min();
                    Ok(MarketRead {
                        rows: dtos
                            .iter()
                            .filter_map(|dto| {
                                let order = self.read_order(dto)?;
                                Some(Listed {
                                    ts: order.created_ms?,
                                    key: order.id.as_str().to_owned(),
                                    item: order,
                                })
                            })
                            .collect(),
                        more_below: oldest.filter(|_| rows.len() >= size),
                    })
                })
                .collect()
        })?;
        Ok(Page {
            items: rows
                .into_iter()
                .map(|row| row.item)
                .filter(|order| {
                    filter.statuses.is_empty() || filter.statuses.contains(&order.status)
                })
                .collect(),
            next_cursor: next.map(|next| cursor_of(filter.product.as_ref(), &markets, &next)),
        })
    }

    /// The markets of a list and the rest of its cursor. A list of several names them in its cursor:
    /// what was learned since the first page must not change which markets the next continues.
    fn past_markets<'a>(
        &self,
        product: Option<&ProductId>,
        cursor: Option<&'a str>,
        most: usize,
    ) -> Result<(Vec<String>, Option<&'a str>)> {
        let cursor = cursor.filter(|cursor| !cursor.is_empty());
        match (product, cursor) {
            (Some(product), cursor) => Ok((vec![product.as_str().to_owned()], cursor)),
            (None, None) => Ok((lock(&self.memory).past_markets(most), None)),
            (None, Some(cursor)) => {
                let (markets, rest) = cursor
                    .split_once(CURSOR_MARKETS)
                    .ok_or_else(foreign_cursor)?;
                let markets: Vec<String> = markets.split(',').map(str::to_owned).collect();
                if markets.iter().any(|market| split_symbol(market).is_none()) {
                    return Err(foreign_cursor());
                }
                Ok((markets, Some(rest)))
            }
        }
    }

    fn read_fill(&self, dto: &FillDto) -> Option<LiveFill> {
        let memory = lock(&self.memory);
        fill_from(
            dto,
            memory.rules(&dto.symbol).map(|rules| rules.base.as_str()),
        )
    }

    /// Trades, newest first: of one order, of one market, or of the markets the account is known to
    /// use. Pionex lists the latest hundred of each request, and an older page is asked for by time
    /// (of an order: by trade number).
    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        if let Some(order) = &filter.order {
            return self.fills_of(order, filter, cursor);
        }
        let limit = page_size(filter.limit, MAX_FILLS);
        let (markets, cursor) =
            self.past_markets(filter.product.as_ref(), cursor, FILLS_AT_ONCE)?;
        let start = filter
            .start_ms
            .filter(|start| *start > 0)
            .map(|start| start.to_string());
        let frontier = first_page(cursor, filter.end_ms)?;
        // The size of an answer cannot be asked for: it is always up to a hundred.
        let (rows, next) = paging::page(frontier.as_ref(), limit, limit, |from, _| {
            markets
                .iter()
                .map(|market| {
                    let end = from.map(|from| from.end_param().to_string());
                    let mut query = vec![("symbol", market.as_str())];
                    query.extend(start.as_deref().map(|start| ("startTime", start)));
                    query.extend(end.as_deref().map(|end| ("endTime", end)));
                    let data = match self.api.read(api::FILLS, &query) {
                        Ok(data) => data,
                        Err(error) if is_unknown_market(&error) => {
                            lock(&self.memory).forget(market);
                            return Ok(MarketRead {
                                rows: Vec::new(),
                                more_below: None,
                            });
                        }
                        Err(error) => return Err(error),
                    };
                    let rows = list_of(&data, "fills").ok_or_else(|| unreadable("the trades"))?;
                    let dtos: Vec<FillDto> = read_rows(rows);
                    let oldest = dtos.iter().filter_map(|dto| parse_ms(&dto.timestamp)).min();
                    Ok(MarketRead {
                        rows: dtos
                            .iter()
                            .filter_map(|dto| {
                                let fill = self.read_fill(dto)?;
                                Some(Listed {
                                    ts: fill.time_ms,
                                    key: fill.id.clone(),
                                    item: fill,
                                })
                            })
                            .collect(),
                        more_below: oldest.filter(|_| rows.len() >= MAX_FILLS),
                    })
                })
                .collect()
        })?;
        Ok(Page {
            items: rows.into_iter().map(|row| row.item).collect(),
            next_cursor: next.map(|next| cursor_of(filter.product.as_ref(), &markets, &next)),
        })
    }

    /// The trades of one order, up to a hundred in a page whatever was asked for: a page is
    /// continued from its oldest trade, so it is never cut short.
    fn fills_of(
        &self,
        order: &OrderId,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        // Not an order Pionex listed: it has no fills.
        let Some((_, number)) = split_id(order.as_str()) else {
            return Ok(Page {
                items: Vec::new(),
                next_cursor: None,
            });
        };
        let number = number.to_string();
        let mut query = vec![("orderId", number.as_str())];
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            let from = cursor
                .strip_prefix(FILL_CURSOR)
                .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
                .ok_or_else(foreign_cursor)?;
            query.push(("fromId", from));
        }
        let data = self.api.read(api::FILLS_BY_ORDER, &query)?;
        let rows = list_of(&data, "fills").ok_or_else(|| unreadable("the trades"))?;
        let dtos: Vec<FillDto> = read_rows(rows);
        let oldest = dtos
            .iter()
            .filter_map(|dto| dto.id.parse::<u64>().ok())
            .min()
            .filter(|_| rows.len() >= MAX_FILLS);
        let mut items: Vec<LiveFill> = dtos
            .iter()
            .filter_map(|dto| self.read_fill(dto))
            .filter(|fill| {
                fill.order_id == *order
                    && filter.start_ms.is_none_or(|start| fill.time_ms >= start)
                    && filter.end_ms.is_none_or(|end| fill.time_ms < end)
            })
            .collect();
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(Page {
            items,
            next_cursor: oldest.map(|id| format!("{FILL_CURSOR}{id}")),
        })
    }
}
