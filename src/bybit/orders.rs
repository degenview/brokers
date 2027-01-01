//! Order operations on a Bybit connection: preview, place, cancel, change, and reading orders and
//! fills.
//!
//! Bybit finds, cancels and amends an order by market and number, so an order's id here is
//! `BTCUSDT:1321003749386327552` (see [`super::mapping::compound_id`]). Lists that name no market
//! are read for the whole spot category, so nothing here needs to remember which markets were used.

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::connection::{BybitConnection, Rates, decode, unreadable};
use super::history::{Cursor, Fetched, handed_out, key_of, merge};
use super::mapping::{client_id_is_valid, compound_id, fill_from, live_order, order_body};
use super::wire::{AckDto, ExecutionList, OrderDto, OrderList, parse_ms};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::edit::{EditIssue, edit_issues};
use crate::model::orders::{
    CancelOutcome, CancelResult, EditOutcome, EditPreview, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder, Problem,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    OrderType, ProductId, Side, TimeInForce,
};

/// The most Bybit lists in one answer of orders (executions allow 100).
const MAX_ORDER_PAGE: u32 = 50;
const MAX_FILL_PAGE: u32 = 100;
const DEFAULT_PAGE: u32 = 50;
const DAY_MS: i64 = 86_400_000;
/// Bybit answers a time range of executions and of unified-account history of at most 7 days.
const RANGE_MS: i64 = 7 * DAY_MS;
/// Bybit allows 500 open spot limit orders; this many pages of 50 are read before a list is called
/// too long.
const MAX_OPEN_PAGES: usize = 20;
/// How many pages of history a search for one order reads at most.
const MAX_SEARCH_PAGES: usize = 20;
/// How far before an order's own time a lookup by client id starts, in milliseconds.
const LOOKBACK_MS: i64 = 120_000;
/// How many empty pages of one history list are stepped over before it is called read.
const MAX_EMPTY_PAGES: usize = 5;
/// The statuses a unified account's order history leaves out unless the request names them
/// (Bybit's order history, read 2026-12-22). Each is asked for on its own.
const HIDDEN_STATUSES: [&str; 3] = ["Cancelled", "Rejected", "Deactivated"];

/// One of the lists Bybit keeps orders in, and what a request adds to select it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Source {
    path: &'static str,
    param: Option<(&'static str, &'static str)>,
}

impl Source {
    /// The orders that may still trade.
    const OPEN: Self = Self {
        path: "/v5/order/realtime",
        param: None,
    };
    /// The few hundred orders that closed most recently.
    const RECENT: Self = Self {
        path: "/v5/order/realtime",
        param: Some(("openOnly", "1")),
    };
    /// Closed orders: on a unified account all but the three [`HIDDEN_STATUSES`].
    const CLOSED: Self = Self {
        path: "/v5/order/history",
        param: None,
    };

    /// The closed orders of one status that history hides unless asked.
    const fn hidden(status: &'static str) -> Self {
        Self {
            path: "/v5/order/history",
            param: Some(("orderStatus", status)),
        }
    }

    /// Every list that can hold an order, whatever became of it. A classic account's lists have
    /// no `openOnly` and no hidden statuses: its history keeps everything closed.
    fn all(unified: bool) -> Vec<Self> {
        let mut sources = vec![Self::OPEN];
        if unified {
            sources.push(Self::RECENT);
        }
        sources.push(Self::CLOSED);
        if unified {
            sources.extend(HIDDEN_STATUSES.map(Self::hidden));
        }
        sources
    }
}

/// The lists of closed orders a history that wants `statuses` is read from. Plain history holds
/// `Filled` and the partly filled then cancelled orders (`PartiallyFilledCanceled`), so it is left
/// out only when nothing but rejected orders are wanted.
fn history_sources(unified: bool, statuses: &[OrderStatus]) -> Vec<Source> {
    if !unified {
        return vec![Source::CLOSED];
    }
    let wants = |status: OrderStatus| statuses.is_empty() || statuses.contains(&status);
    let mut sources = Vec::new();
    if statuses.is_empty() || statuses.iter().any(|status| *status != OrderStatus::Failed) {
        sources.push(Source::CLOSED);
    }
    if wants(OrderStatus::Cancelled) {
        sources.push(Source::hidden("Cancelled"));
        sources.push(Source::hidden("Deactivated"));
    }
    if wants(OrderStatus::Failed) {
        sources.push(Source::hidden("Rejected"));
    }
    sources
}

/// How a cancel must address an order. Bybit cancels what the request's `orderFilter` names, an
/// ordinary order when it names nothing.
#[derive(Debug, Eq, PartialEq)]
enum CancelRoute {
    Ordinary,
    Filter(&'static str),
    /// A kind of order the cancel endpoint documents no filter for.
    Unsupported(String),
}

/// The way to cancel an order from an open-orders row. Only an order still waiting for its trigger
/// is not an ordinary order: once triggered it rests in the book as one.
fn cancel_route(dto: &OrderDto) -> CancelRoute {
    if dto.order_status != "Untriggered" {
        return CancelRoute::Ordinary;
    }
    match dto.stop_order_type.as_str() {
        "Stop" => CancelRoute::Filter("StopOrder"),
        "tpslOrder" => CancelRoute::Filter("tpslOrder"),
        other => CancelRoute::Unsupported(format!(
            "This is a conditional order of a kind ({}) that DegenView cannot cancel. Cancel it on Bybit.",
            if other.is_empty() { "unnamed" } else { other }
        )),
    }
}

/// The order `matches` picks out of one list's answer. A row that is there but cannot be read is an
/// error: it may be the very order, so the list is not evidence that the order is absent.
fn read_row(orders: &[OrderDto], matches: impl Fn(&OrderDto) -> bool) -> Result<Option<LiveOrder>> {
    orders
        .iter()
        .find(|dto| matches(dto))
        .map(|dto| live_order(dto).ok_or_else(|| unreadable("an order")))
        .transpose()
}

/// What an order is expected to come to, from the prices at hand. All of it an estimate: Bybit
/// states none of it before the order is placed (it has no order-test endpoint).
#[derive(Debug, Default, PartialEq)]
pub(super) struct Estimate {
    pub base: Option<Decimal>,
    pub quote: Option<Decimal>,
    pub price: Option<Decimal>,
    pub fees: Option<Decimal>,
    pub total: Option<Decimal>,
}

pub(super) fn estimate(
    draft: &OrderDraft,
    bid: Option<Decimal>,
    ask: Option<Decimal>,
    rates: Option<&Rates>,
) -> Estimate {
    let book_side = match draft.side {
        Side::Buy => ask,
        Side::Sell => bid,
    };
    let price = draft.working_price().or(book_side);
    let (base, quote) = match (&draft.kind, price) {
        (
            OrderKind::Market {
                size: OrderSize::Quote(amount),
            },
            price,
        ) => (price.and_then(|p| amount.checked_div(p)), Some(*amount)),
        (_, Some(price)) => {
            let base = draft.base_size();
            (base, base.and_then(|b| b.checked_mul(price)))
        }
        (_, None) => (draft.base_size(), None),
    };
    // Who pays which rate depends on whether the order takes from the book or rests on it.
    let takes = match &draft.kind {
        OrderKind::Market { .. } | OrderKind::StopLimit { .. } | OrderKind::Trigger { .. } => {
            Some(true)
        }
        OrderKind::Limit {
            tif,
            post_only,
            price,
            ..
        } => {
            if *post_only {
                Some(false)
            } else if matches!(
                tif,
                TimeInForce::ImmediateOrCancel | TimeInForce::FillOrKill
            ) {
                Some(true)
            } else {
                match (draft.side, bid, ask) {
                    (Side::Buy, _, Some(ask)) => Some(*price >= ask),
                    (Side::Sell, Some(bid), _) => Some(*price <= bid),
                    _ => None,
                }
            }
        }
    };
    let fees = match (rates, takes, quote) {
        (Some(rates), Some(takes), Some(quote)) => quote
            .checked_mul(if takes { rates.taker } else { rates.maker })
            .map(|fee| fee.max(Decimal::ZERO)),
        _ => None,
    };
    // The total is the order's value with the fee on top of a buy and off a sale: an estimate (the
    // fee is really charged in a coin Bybit's rule picks, see the adapter's notes).
    let total = match (quote, fees, draft.side) {
        (Some(quote), Some(fees), Side::Buy) => Some(quote + fees),
        (Some(quote), Some(fees), Side::Sell) => Some(quote - fees),
        _ => None,
    };
    Estimate {
        base,
        quote,
        price,
        fees,
        total,
    }
}

fn page_size(asked: u32, most: u32) -> u32 {
    if asked == 0 { DEFAULT_PAGE } else { asked }.clamp(1, most)
}

/// A time range Bybit accepts: at most 7 days. A range that is longer is cut to its newest week,
/// which is what a person looking at a history wants first. One end alone is passed on as it is.
fn clamp_range(start: Option<i64>, end: Option<i64>) -> (Option<i64>, Option<i64>) {
    match (start, end) {
        (Some(start), Some(end)) if end - start > RANGE_MS => (Some(end - RANGE_MS), Some(end)),
        other => other,
    }
}

/// A pull-down of a list's own cursor: Bybit's, as it is, or nothing.
fn cursor_of(token: &str) -> Option<String> {
    (!token.is_empty()).then(|| token.to_owned())
}

impl BybitConnection {
    /// Bybit cannot check an order without placing it, so a preview is the figures worked out here
    /// from the best prices and the market's fee rates. The market's own rules are checked before
    /// (the model validates a draft against them) and by Bybit when the order is sent.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        // An order that cannot be made at all (a stop order) is said so now, not when it is sent.
        order_body(draft, None, self.unified)?;
        let (bid, ask) = match Connection::quote(self, &draft.product) {
            Ok(quote) => (quote.bid, quote.ask),
            Err(_) => (None, None),
        };
        let rates = self.rates_for(&draft.product);
        let figures = estimate(draft, bid, ask, rates.as_ref());
        Ok(OrderPreview {
            order_total: figures.total,
            fees: figures.fees,
            base_size: figures.base,
            quote_size: figures.quote,
            best_bid: bid,
            best_ask: ask,
            estimated_average_price: figures.price,
            slippage: None,
            problems: Vec::new(),
            warnings: Vec::new(),
            worst_price: None,
            position: None,
        })
    }

    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        // Nothing is sent when the key cannot trade, or under an id Bybit would not take: it could
        // not be looked up either.
        if let Some(reason) = self.block_reason() {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                format!("{reason} Nothing was sent."),
            ));
        }
        if !client_id_is_valid(client_id.as_str()) {
            return Err(BrokerError::invalid(
                "This order's id is not one Bybit accepts. Nothing was sent.",
            ));
        }
        let body = order_body(draft, Some(client_id.as_str()), self.unified)?;
        let ack: AckDto = ack_of(self.api.write("/v5/order/create", &body)?)?;
        // Bybit answered "accepted"; from here a reply without the order's number still means it
        // may have acted.
        let number = ack.order_id.trim();
        if number.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Bybit accepted the order but did not say which one. It must be looked up.",
            ));
        }
        Ok(PlacedOrder {
            order_id: OrderId::new(compound_id(draft.product.as_str(), number)),
            product: draft.product.clone(),
            side: draft.side,
        })
    }

    pub(super) fn do_cancel(&self, orders: &[OrderId]) -> Result<Vec<CancelResult>> {
        let mut results: Vec<CancelResult> = Vec::with_capacity(orders.len());
        let mut stopped = false;
        for id in orders {
            if stopped {
                results.push(CancelResult {
                    order_id: id.clone(),
                    outcome: CancelOutcome::Rejected(
                        "Not sent: an earlier cancel failed, so this one was not tried.".to_owned(),
                    ),
                });
                continue;
            }
            match self.cancel_one(id) {
                Ok(outcome) => results.push(CancelResult {
                    order_id: id.clone(),
                    outcome,
                }),
                // Nothing was done yet: the whole request failed.
                Err(error) if results.is_empty() => return Err(error),
                // Earlier cancels were sent and answered: their results stand.
                Err(error) => {
                    results.push(CancelResult {
                        order_id: id.clone(),
                        outcome: CancelOutcome::Rejected(error.to_string()),
                    });
                    stopped = true;
                }
            }
        }
        Ok(results)
    }

    /// One cancel. An `Err` means the request as a whole cannot go on (the key, the rate limit);
    /// what became of this one order is an `Ok`.
    fn cancel_one(&self, id: &OrderId) -> Result<CancelOutcome> {
        let Some((symbol, number)) = Self::parse_id(id) else {
            return Ok(CancelOutcome::Rejected(
                "This is not an order that Bybit listed.".to_owned(),
            ));
        };
        // Bybit looks for an order in the kind of list the cancel names, an ordinary order unless
        // told otherwise, and leaves a conditional order alone when it is not. Which kind this is
        // is read first; nothing is sent when it cannot be.
        let open = self.read_orders(
            Source::OPEN,
            &[
                ("category", "spot"),
                ("symbol", symbol.as_str()),
                ("orderId", number.as_str()),
            ],
        )?;
        let route = open
            .0
            .iter()
            .find(|dto| dto.order_id == number)
            .map_or(CancelRoute::Ordinary, cancel_route);
        let mut body = json!({"category": "spot", "symbol": symbol, "orderId": number});
        match route {
            CancelRoute::Ordinary => {}
            CancelRoute::Filter(filter) => body["orderFilter"] = json!(filter),
            CancelRoute::Unsupported(text) => return Ok(CancelOutcome::Rejected(text)),
        }
        match self.api.write("/v5/order/cancel", &body) {
            // Accepted is not cancelled: the order's own state says when it is.
            Ok(_) => Ok(CancelOutcome::Requested),
            // "Filled, cancelled or not there": reading the order says which.
            Err(error) if error.kind == ErrorKind::NotFound => Ok(self.why_not_open(id, &error)),
            Err(error) => match error.kind {
                ErrorKind::Rejected | ErrorKind::Invalid => {
                    Ok(CancelOutcome::Rejected(error.to_string()))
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
                OrderStatus::Cancelled | OrderStatus::Expired | OrderStatus::Failed => {
                    CancelOutcome::NotFound
                }
                _ => CancelOutcome::Rejected(refusal.to_string()),
            },
            Err(error) if error.kind == ErrorKind::NotFound => CancelOutcome::NotFound,
            Err(_) => CancelOutcome::Rejected(refusal.to_string()),
        }
    }

    /// The orders of one answer, and where the next page starts. An answer without its list of
    /// orders is an error (see [`super::wire`]), never an empty page.
    fn read_orders(
        &self,
        source: Source,
        query: &[(&str, &str)],
    ) -> Result<(Vec<OrderDto>, Option<String>)> {
        let mut query = query.to_vec();
        query.extend(source.param);
        let list: OrderList = decode(self.api.read(source.path, &query)?, "the orders")?;
        let next = cursor_of(&list.next_page_cursor);
        Ok((list.list, next))
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let Some((symbol, number)) = Self::parse_id(id) else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that Bybit listed.",
            ));
        };
        let filter = [
            ("category", "spot"),
            ("symbol", symbol.as_str()),
            ("orderId", number.as_str()),
        ];
        // Every list an order can be in: the open ones, the recently closed, the history.
        for source in Source::all(self.unified) {
            let (orders, _) = self.read_orders(source, &filter)?;
            if let Some(order) = read_row(&orders, |dto| dto.order_id == number)? {
                return Ok(order);
            }
        }
        Err(BrokerError::new(
            ErrorKind::NotFound,
            "Bybit has no such order.",
        ))
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let mut orders = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_OPEN_PAGES {
            let mut query = vec![("category", "spot"), ("limit", "50")];
            if let Some(cursor) = &cursor {
                query.push(("cursor", cursor));
            }
            let (page, next) = self.read_orders(Source::OPEN, &query)?;
            orders.extend(page.iter().filter_map(live_order));
            match next {
                Some(next) if !page.is_empty() => cursor = Some(next),
                _ => return Ok(orders),
            }
        }
        // Better no list than one that quietly leaves orders out.
        Err(BrokerError::new(
            ErrorKind::Transient,
            "Bybit has more open orders than can be read at once.",
        ))
    }

    /// The order placed under `client_id`, in one market or in any: among the open orders, the
    /// recently closed ones and the history (every list Bybit keeps orders in). "No such order" is
    /// answered only when every list was read to the end (or back past the time the order was sent)
    /// and none has it: a list that could not be read, or that came back without its orders, is an
    /// error, because the order may be in it.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        product: Option<&ProductId>,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let wanted = client_id.as_str();
        if !client_id_is_valid(wanted) {
            return Ok(None);
        }
        let horizon = since_ms - LOOKBACK_MS;
        for source in Source::all(self.unified) {
            let mut cursor: Option<String> = None;
            let mut pages = 0;
            loop {
                let mut query = vec![
                    ("category", "spot"),
                    ("orderLinkId", wanted),
                    ("limit", "50"),
                ];
                if let Some(product) = product {
                    query.push(("symbol", product.as_str()));
                }
                if let Some(cursor) = &cursor {
                    query.push(("cursor", cursor));
                }
                let (page, next) = self.read_orders(source, &query)?;
                pages += 1;
                if let Some(found) = read_row(&page, |dto| dto.order_link_id == wanted)? {
                    return Ok(Some(found));
                }
                let oldest = page.iter().map(|dto| parse_ms(&dto.created_time)).min();
                // Newest first: once a page reaches back past the time of sending, nothing older
                // can be the order.
                let past = oldest.is_some_and(|time| time > 0 && time < horizon);
                match next {
                    Some(next) if !page.is_empty() && !past => {
                        if pages == MAX_SEARCH_PAGES {
                            // Better no answer than "not there" from a list not read to its end.
                            return Err(BrokerError::new(
                                ErrorKind::Transient,
                                "Bybit has too many orders to search for this one.",
                            ));
                        }
                        cursor = Some(next);
                    }
                    _ => break,
                }
            }
        }
        Ok(None)
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let limit = page_size(filter.limit, MAX_ORDER_PAGE);
        let limit_text = limit.to_string();
        // A classic account's spot history has no time range.
        let (start, end) = if self.unified {
            clamp_range(filter.start_ms, filter.end_ms)
        } else {
            (None, None)
        };
        let begin = start.map(|ms| ms.max(0).to_string());
        let finish = end.map(|ms| ms.max(0).to_string());
        let mut query = vec![("category", "spot"), ("limit", limit_text.as_str())];
        if let Some(product) = &filter.product {
            query.push(("symbol", product.as_str()));
        }
        if let Some(begin) = &begin {
            query.push(("startTime", begin));
        }
        if let Some(finish) = &finish {
            query.push(("endTime", finish));
        }
        let cursor = cursor.filter(|c| !c.is_empty());
        let sources = history_sources(self.unified, &filter.statuses);
        let (rows, next_cursor) = match sources.as_slice() {
            // One list: Bybit's own cursor goes through as it is.
            [source] => {
                let mut query = query;
                if let Some(cursor) = cursor {
                    query.push(("cursor", cursor));
                }
                self.read_orders(*source, &query)?
            }
            _ => {
                let before = match cursor {
                    Some(text) => Cursor::decode(text, sources.len())?,
                    None => Cursor::start(sources.len()),
                };
                let mut pages = Vec::with_capacity(sources.len());
                for (source, position) in sources.iter().zip(&before.lists) {
                    pages.push(if position.done {
                        None
                    } else {
                        Some(self.read_history_page(
                            *source,
                            &query,
                            position.at.clone(),
                            &before,
                        )?)
                    });
                }
                let merged = merge(&before, pages, usize::try_from(limit).unwrap_or(1));
                let next = (!merged.cursor.is_done()).then(|| merged.cursor.encode());
                (merged.rows, next)
            }
        };
        let items = rows
            .iter()
            .filter_map(live_order)
            .filter(|order| {
                (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                    && filter.product.as_ref().is_none_or(|p| p == &order.product)
                    && filter
                        .start_ms
                        .is_none_or(|start| order.created_ms.is_none_or(|time| time >= start))
                    && filter
                        .end_ms
                        .is_none_or(|end| order.created_ms.is_none_or(|time| time <= end))
            })
            .collect();
        Ok(Page { items, next_cursor })
    }

    /// The page of one history list that `at` names, without the orders already handed out by an
    /// earlier page of the merged list. Pages that are left empty by that are stepped over.
    fn read_history_page(
        &self,
        source: Source,
        query: &[(&str, &str)],
        mut at: Option<String>,
        before: &Cursor,
    ) -> Result<Fetched> {
        for _ in 0..MAX_EMPTY_PAGES {
            let mut query = query.to_vec();
            if let Some(cursor) = &at {
                query.push(("cursor", cursor));
            }
            let (mut rows, next) = self.read_orders(source, &query)?;
            rows.retain(|dto| !handed_out(&key_of(dto), before.mark.as_ref()));
            match next {
                Some(next) if rows.is_empty() => at = Some(next),
                next => return Ok(Fetched { at, rows, next }),
            }
        }
        // Many pages with nothing new on them: this call gives up the stretch, and the list goes on
        // from the page reached.
        Ok(Fetched {
            next: at.clone(),
            at,
            rows: Vec::new(),
        })
    }

    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let limit = page_size(filter.limit, MAX_FILL_PAGE).to_string();
        let (start, end) = clamp_range(filter.start_ms, filter.end_ms);
        let begin = start.map(|ms| ms.max(0).to_string());
        let finish = end.map(|ms| ms.max(0).to_string());
        let order = match &filter.order {
            Some(id) => match Self::parse_id(id) {
                Some(parts) => Some(parts),
                // Not an order Bybit listed: it has no fills.
                None => {
                    return Ok(Page {
                        items: Vec::new(),
                        next_cursor: None,
                    });
                }
            },
            None => None,
        };
        let mut query = vec![("category", "spot"), ("limit", limit.as_str())];
        if let Some((symbol, number)) = &order {
            query.push(("symbol", symbol));
            query.push(("orderId", number));
        } else if let Some(product) = &filter.product {
            query.push(("symbol", product.as_str()));
        }
        if let Some(begin) = &begin {
            query.push(("startTime", begin));
        }
        if let Some(finish) = &finish {
            query.push(("endTime", finish));
        }
        if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
            query.push(("cursor", cursor));
        }
        let list: ExecutionList = decode(
            self.api.read("/v5/execution/list", &query)?,
            "the executions",
        )?;
        let next_cursor = cursor_of(&list.next_page_cursor);
        let mut items: Vec<LiveFill> = list
            .list
            .iter()
            .filter_map(|dto| {
                let listing = self.listing_of(&dto.symbol);
                fill_from(
                    dto,
                    listing.as_ref().map(|l| l.base.as_str()),
                    listing.as_ref().map(|l| l.quote.as_str()),
                )
            })
            .filter(|fill| filter.product.as_ref().is_none_or(|p| p == &fill.product))
            .collect();
        // Newest first by when the trade happened.
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(Page { items, next_cursor })
    }

    /// Why an order cannot be changed in place here, before anything is read or sent.
    fn check_editable(order: &LiveOrder, change: &OrderChange) -> Result<()> {
        if order.order_type != OrderType::Limit {
            return Err(BrokerError::unsupported(
                "Bybit orders are changed in place only when they are limit orders. Cancel this one and place a new one.",
            ));
        }
        if change.stop_price.is_some() {
            return Err(BrokerError::invalid(
                "A limit order has no stop price to change.",
            ));
        }
        if change.is_empty() {
            return Err(BrokerError::invalid("There is nothing to change."));
        }
        Ok(())
    }

    pub(super) fn do_preview_edit(
        &self,
        order: &LiveOrder,
        change: &OrderChange,
    ) -> Result<EditPreview> {
        Self::check_editable(order, change)?;
        let spec = Connection::product(self, &order.product)?;
        let problems = edit_issues(order, change, &spec)
            .into_iter()
            .map(|issue| issue_problem(&issue))
            .collect();
        let (bid, ask) = match Connection::quote(self, &order.product) {
            Ok(quote) => (quote.bid, quote.ask),
            Err(_) => (None, None),
        };
        // The figures of the order as it would stand: the new price and the new total size.
        let price = change.price.or(order.limit_price);
        let size = change.size.or(match order.size {
            Some(OrderSize::Base(size)) => Some(size),
            _ => None,
        });
        let figures = match (price, size) {
            (Some(price), Some(size)) => {
                let draft = OrderDraft {
                    product: order.product.clone(),
                    side: order.side,
                    kind: OrderKind::Limit {
                        base_size: size,
                        price,
                        tif: order.tif.unwrap_or(TimeInForce::GoodTilCancelled),
                        post_only: order.post_only,
                    },
                    approved: Default::default(),
                    reduce_only: false,
                };
                let rates = self.rates_for(&order.product);
                estimate(&draft, bid, ask, rates.as_ref())
            }
            _ => Estimate::default(),
        };
        Ok(EditPreview {
            order_total: figures.total,
            fees: figures.fees,
            base_size: figures.base,
            quote_size: figures.quote,
            best_bid: bid,
            best_ask: ask,
            problems,
            // The runtime stamps the order the preview was worked out for.
            base: None,
        })
    }

    pub(super) fn do_amend(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditOutcome> {
        Self::check_editable(order, change)?;
        if let Some(reason) = self.block_reason() {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                format!("{reason} Nothing was sent."),
            ));
        }
        let Some((symbol, number)) = Self::parse_id(&order.id) else {
            return Err(BrokerError::invalid(
                "This is not an order that Bybit listed.",
            ));
        };
        let current_size = match order.size {
            Some(OrderSize::Base(size)) => Some(size),
            _ => None,
        };
        let mut body = serde_json::Map::new();
        body.insert("category".into(), json!("spot"));
        body.insert("symbol".into(), Value::String(symbol));
        body.insert("orderId".into(), Value::String(number));
        let fixed = body.len();
        // Only what differs is sent: `qty` is the new *total* size, `price` the new price.
        if let Some(size) = change.size.filter(|size| Some(*size) != current_size) {
            body.insert("qty".into(), Value::String(size.to_string()));
        }
        if let Some(price) = change
            .price
            .filter(|price| Some(*price) != order.limit_price)
        {
            body.insert("price".into(), Value::String(price.to_string()));
        }
        if body.len() == fixed {
            return Err(BrokerError::invalid("That is how the order already is."));
        }
        self.api.write("/v5/order/amend", &Value::Object(body))?;
        // Accepted is not applied for one case: a post-only order of a unified account that would
        // now take is refused afterwards, on the stream. The order's own state says how it went.
        Ok(EditOutcome::Native)
    }
}

fn ack_of(result: Value) -> Result<AckDto> {
    serde_json::from_value(result).map_err(|_| {
        BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Bybit's reply to the request could not be read. It may have been carried out.",
        )
    })
}

fn issue_problem(issue: &EditIssue) -> Problem {
    match issue {
        EditIssue::PriceOffIncrement {
            increment,
            nearest_below,
        } => Problem {
            code: Some("PRICE_OFF_INCREMENT".to_owned()),
            text: format!(
                "The price must be a multiple of {increment}. The nearest below is {nearest_below}."
            ),
        },
        EditIssue::SizeOffIncrement { increment } => Problem {
            code: Some("SIZE_OFF_INCREMENT".to_owned()),
            text: format!("The size must be a multiple of {increment}."),
        },
        EditIssue::SizeBelowMinimum { minimum } => Problem {
            code: Some("SIZE_BELOW_MINIMUM".to_owned()),
            text: format!("The size is below this market's minimum of {minimum}."),
        },
        EditIssue::SizeBelowFilled => Problem {
            code: Some("SIZE_BELOW_FILLED".to_owned()),
            text: "The size cannot be less than what has already filled.".to_owned(),
        },
    }
}

#[cfg(test)]
mod estimate_tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn rates() -> Rates {
        Rates {
            maker: d("0.0008"),
            taker: d("0.001"),
        }
    }

    fn limit(side: Side, price: &str, tif: TimeInForce, post_only: bool) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side,
            kind: OrderKind::Limit {
                base_size: d("2"),
                price: d(price),
                tif,
                post_only,
            },
            approved: Default::default(),
            reduce_only: false,
        }
    }

    #[test]
    fn a_resting_limit_pays_the_maker_rate_and_a_crossing_one_the_taker_rate() {
        let (bid, ask) = (Some(d("99")), Some(d("101")));
        let resting = estimate(
            &limit(Side::Buy, "100", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(resting.quote, Some(d("200")));
        assert_eq!(resting.fees, Some(d("0.16")));
        assert_eq!(resting.total, Some(d("200.16")));
        let crossing = estimate(
            &limit(Side::Buy, "102", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(crossing.fees, Some(d("0.204")), "taker on 204");
        let selling = estimate(
            &limit(Side::Sell, "100", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(
            selling.total,
            Some(d("199.84")),
            "a sale receives less the fee"
        );
    }

    #[test]
    fn post_only_pays_the_maker_rate_and_immediate_orders_the_taker_rate() {
        let post = estimate(
            &limit(Side::Buy, "200", TimeInForce::GoodTilCancelled, true),
            None,
            None,
            Some(&rates()),
        );
        assert_eq!(post.fees, Some(d("0.32")));
        let ioc = estimate(
            &limit(Side::Buy, "50", TimeInForce::ImmediateOrCancel, false),
            None,
            None,
            Some(&rates()),
        );
        assert_eq!(ioc.fees, Some(d("0.1")));
    }

    #[test]
    fn a_rebate_is_not_a_negative_fee_and_missing_figures_stay_missing() {
        let rebate = Rates {
            maker: d("-0.0001"),
            taker: d("0.001"),
        };
        let post = estimate(
            &limit(Side::Buy, "100", TimeInForce::GoodTilCancelled, true),
            None,
            None,
            Some(&rebate),
        );
        assert_eq!(post.fees, Some(Decimal::ZERO));
        let none = estimate(
            &limit(Side::Buy, "100", TimeInForce::GoodTilCancelled, false),
            None,
            None,
            None,
        );
        assert_eq!((none.fees, none.total), (None, None));
        assert_eq!(none.quote, Some(d("200")));
        let spend = estimate(
            &OrderDraft {
                product: ProductId::new("BTCUSDT"),
                side: Side::Buy,
                kind: OrderKind::Market {
                    size: OrderSize::Quote(d("50")),
                },
                approved: Default::default(),
                reduce_only: false,
            },
            None,
            Some(d("100")),
            Some(&rates()),
        );
        assert_eq!((spend.base, spend.quote), (Some(d("0.5")), Some(d("50"))));
        assert_eq!(spend.fees, Some(d("0.05")));
    }

    #[test]
    fn time_ranges_and_page_sizes_are_kept_inside_what_bybit_answers() {
        let day = DAY_MS;
        assert_eq!(
            clamp_range(Some(0), Some(30 * day)),
            (Some(23 * day), Some(30 * day))
        );
        assert_eq!(
            clamp_range(Some(day), Some(2 * day)),
            (Some(day), Some(2 * day))
        );
        assert_eq!(clamp_range(Some(day), None), (Some(day), None));
        assert_eq!(clamp_range(None, None), (None, None));
        assert_eq!(page_size(0, MAX_ORDER_PAGE), DEFAULT_PAGE);
        assert_eq!(page_size(500, MAX_ORDER_PAGE), 50);
        assert_eq!(page_size(500, MAX_FILL_PAGE), 100);
        assert_eq!(page_size(7, MAX_FILL_PAGE), 7);
        assert_eq!(cursor_of(""), None);
        assert_eq!(cursor_of("page%3A1").as_deref(), Some("page%3A1"));
    }
}
