//! Order operations on a Bitvavo connection: preview, place, cancel, change, and reading orders
//! and fills.
//!
//! Bitvavo finds, cancels and updates an order by market and id, so an order's id here is
//! `BTC-EUR:1be6d0df-…` (see [`super::mapping::compound_id`]). Its lists are per market (an order
//! list and a trade list name one; only the open orders can be listed for the whole account), so
//! a list of everything asks the markets the connection has learned the account uses (see
//! [`super::connection::Memory`]).

use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::HashMap;

use super::api::order_is_absent;
use super::connection::{BitvavoConnection, object_of, rows_of};
use super::mapping::{
    self, compound_id, fill_from, is_uuid, order_body, order_from, parse_id, trade_side,
    update_body,
};
use super::paging::{self, Frontier, Listed, MarketRead};
use super::wire::{FeesDto, OrderDto, TradeDto, opt_decimal, value_ms};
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

/// The most Bitvavo lists in one answer of orders or trades.
const MAX_PAGE: u32 = 1000;
const DEFAULT_PAGE: u32 = 50;
const DAY_MS: i64 = 86_400_000;
/// How much time one request for trades may span. Bitvavo's lists of trades answer "a period of up
/// to 24 hours" and say `end` "cannot be more than 24 hours after" `start`; a minute under the day
/// leaves room for whichever way that limit, and the millisecond past the boundary a page asks
/// for, is counted.
const TRADE_WINDOW_MS: i64 = DAY_MS - 60_000;
/// The most pages of one market a lookup by client id reads before it gives up and says it
/// could not tell (each is 1000 orders, weighing 5).
const LOOKUP_PAGES: usize = 10;
/// How far back a list of fills with no start reaches, over as many pages as are asked for.
const DEFAULT_LOOKBACK_DAYS: i64 = 7;
/// How many markets a list of everything asks (each costs Bitvavo's weight of 5).
const MAX_MARKETS: usize = 8;
/// How many orders' sides one answer of fills may look up (each costs a weight of 1).
const MAX_SIDE_LOOKUPS: usize = 20;
/// How far before an order's own time a lookup by client id starts, in milliseconds.
const LOOKBACK_MS: i64 = 120_000;

/// What Bitvavo's fee rates are, as fractions (0.0025 is 0.25%).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Rates {
    pub maker: Decimal,
    pub taker: Decimal,
}

/// What an order is expected to come to, from the prices at hand. All of it an estimate: Bitvavo
/// states none of it before the order is placed.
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
    // The total is the order's value with the fee on top of a buy and off a sale: an estimate.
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

fn page_size(asked: u32) -> u32 {
    if asked == 0 { DEFAULT_PAGE } else { asked }.clamp(1, MAX_PAGE)
}

/// What reading a list of orders for one client id found.
struct Scan {
    found: Option<LiveOrder>,
    /// How many rows the list had.
    rows: usize,
    /// The oldest creation time among the rows read before the end (or the order), when told.
    oldest: Option<i64>,
}

/// A list that could not be searched with certainty: it stays unconfirmed, which is never "not
/// placed".
fn unreadable_listing() -> BrokerError {
    BrokerError::new(
        ErrorKind::OutcomeUnknown,
        "Bitvavo's list of orders could not be read in full, so this order could not be confirmed either way.",
    )
}

impl BitvavoConnection {
    /// The fee rates of a market's category, from Bitvavo. Estimates only: the order's own fee is
    /// what is charged.
    fn rates_for(&self, product: &ProductId) -> Option<Rates> {
        let value = self
            .api
            .read("/v2/account/fees", &[("market", product.as_str())])
            .ok()?;
        let dto: FeesDto = object_of(value)?;
        Some(Rates {
            maker: opt_decimal(&dto.maker)?,
            taker: opt_decimal(&dto.taker)?,
        })
    }

    /// The assets of a market held, and what of the quote asset is free, from the balance.
    fn available(&self, asset: &str) -> Result<Decimal> {
        Ok(Connection::balances(self)?
            .iter()
            .filter(|balance| balance.asset.eq_ignore_ascii_case(asset))
            .map(|balance| balance.available)
            .sum())
    }

    /// Bitvavo cannot check an order without placing it, so a preview is the figures worked out
    /// here from the best prices and the market's fee rates, checked against what the account
    /// holds. The market's own rules are checked before (the model validates a draft against
    /// them) and by Bitvavo when the order is sent.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        let mut preview = OrderPreview::default();
        // An order that cannot be made at all is said so now, next to the figures.
        if let Err(error) = order_body(draft, "preview") {
            preview.problems.push(Problem {
                code: None,
                text: error.to_string(),
            });
        }
        let (bid, ask) = match Connection::quote(self, &draft.product) {
            Ok(quote) => (quote.bid, quote.ask),
            Err(_) => (None, None),
        };
        let rates = self.rates_for(&draft.product);
        let figures = estimate(draft, bid, ask, rates.as_ref());
        preview.order_total = figures.total;
        preview.fees = figures.fees;
        preview.base_size = figures.base;
        preview.quote_size = figures.quote;
        preview.best_bid = bid;
        preview.best_ask = ask;
        preview.estimated_average_price = figures.price;

        // What the account can pay for, or has to sell.
        let (base, quote) = draft
            .product
            .as_str()
            .split_once('-')
            .unwrap_or((draft.product.as_str(), ""));
        match draft.side {
            Side::Buy => {
                if let Some(total) = figures.total.or(figures.quote)
                    && let Ok(free) = self.available(quote)
                    && free < total
                {
                    preview.problems.push(Problem {
                        code: Some("INSUFFICIENT_BALANCE".to_owned()),
                        text: format!(
                            "Bitvavo says {} {quote} is available, less than this order's estimated cost of {}.",
                            free.normalize(),
                            total.round_dp(8).normalize()
                        ),
                    });
                }
            }
            Side::Sell => {
                if let Some(size) = draft.base_size()
                    && let Ok(free) = self.available(base)
                    && free < size
                {
                    preview.problems.push(Problem {
                        code: Some("INSUFFICIENT_BALANCE".to_owned()),
                        text: format!(
                            "Bitvavo says {} {base} is available to sell, fewer than this order's {}.",
                            free.normalize(),
                            size.normalize()
                        ),
                    });
                }
            }
        }
        if matches!(draft.kind, OrderKind::Market { .. }) && figures.price.is_some() {
            preview.warnings.push(
                "A market order fills at the price the market has when it reaches it. The figures here use the best price in the order book now."
                    .to_owned(),
            );
        }
        if rates.is_some() {
            preview.warnings.push(
                "The fee is worked out from Bitvavo's rate for your fee tier, the maker rate for an order that rests in the book and the taker rate for one that fills at once."
                    .to_owned(),
            );
        }
        Ok(preview)
    }

    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        // Nothing is sent under an id Bitvavo would refuse or that could not be looked up again.
        if !is_uuid(client_id.as_str()) {
            return Err(BrokerError::invalid(
                "This order's id is not one Bitvavo accepts. Nothing was sent.",
            ));
        }
        let body = order_body(draft, client_id.as_str())?;
        let answer = self.api.place("/v2/order", &body)?;
        // Bitvavo answered "accepted"; from here a reply without the order's id still means it
        // may have acted.
        let unconfirmed = || {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Bitvavo accepted the order but did not say which one. It must be looked up.",
            )
        };
        let dto: OrderDto = object_of(answer).ok_or_else(unconfirmed)?;
        if !is_uuid(&dto.order_id) {
            return Err(unconfirmed());
        }
        let id = OrderId::new(compound_id(draft.product.as_str(), &dto.order_id));
        self.remember_placed(&id, &draft.product, draft.side);
        Ok(PlacedOrder {
            order_id: id,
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
        let Some((market, uuid)) = parse_id(id) else {
            return Ok(CancelOutcome::Rejected(
                "This is not an order that Bitvavo listed.".to_owned(),
            ));
        };
        let operator = mapping::OPERATOR_ID.to_string();
        match self.api.cancel(
            "/v2/order",
            &[
                ("market", &market),
                ("orderId", &uuid),
                ("operatorId", &operator),
            ],
        ) {
            // Accepted is not cancelled: the order's own state says when it is.
            Ok(_) => Ok(CancelOutcome::Requested),
            // "Filled, cancelled or not there": reading the order says which.
            Err(error) if order_is_absent(&error) => Ok(self.why_not_open(id, &error)),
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
            Err(error) if order_is_absent(&error) => CancelOutcome::NotFound,
            Err(_) => CancelOutcome::Rejected(refusal.to_string()),
        }
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let Some((market, uuid)) = parse_id(id) else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that Bitvavo listed.",
            ));
        };
        let value = self
            .api
            .read("/v2/order", &[("market", &market), ("orderId", &uuid)])?;
        let order = object_of::<OrderDto>(value)
            .as_ref()
            .and_then(|dto| order_from(dto, Some(&market)))
            // An answer about another order proves nothing about this one.
            .filter(|order| order.id == *id)
            .ok_or_else(|| BrokerError::new(ErrorKind::NotFound, "Bitvavo has no such order."))?;
        self.remember(&order);
        Ok(order)
    }

    /// Every order that may still trade, across all markets (one request, weighing 100 of
    /// Bitvavo's 1000 a minute: it is read when the account is synced, not on a timer).
    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let rows = self.api.read("/v2/ordersOpen", &[])?;
        let mut orders: Vec<LiveOrder> = Vec::new();
        for order in rows_of::<OrderDto>(rows)
            .iter()
            .filter_map(|dto| order_from(dto, None))
        {
            if !orders.iter().any(|o| o.id == order.id) {
                self.remember(&order);
                orders.push(order);
            }
        }
        Ok(orders)
    }

    /// The order placed under `client_id`, found by asking Bitvavo for it by that id (the open
    /// orders and, when the market is known, `GET /order` by `clientOrderId`) and then by reading
    /// the market's orders back to before the order was made.
    ///
    /// Only a *conclusive* miss is `None`: the whole window was read, every row was readable and
    /// none was ours. A page that cannot reach the start of the window, a row whose client id
    /// cannot be read, any failed read, and a row that is ours but cannot be read are all an error
    /// (the order stays unconfirmed), because `None` lets the caller record "not placed" and send
    /// the order again.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        product: Option<&ProductId>,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        if !is_uuid(client_id.as_str()) {
            return Ok(None);
        }
        let wanted = client_id.as_str();
        // Bitvavo's lists are filtered by its own clock: the time the application kept is
        // converted with the offset measured, and a margin is kept on either side.
        let window_start = self
            .server_time_of(since_ms)
            .saturating_sub(LOOKBACK_MS)
            .max(0);
        let markets: Vec<String> = match product {
            Some(product) => {
                let market = product.as_str();
                if let Some(order) = self.find_directly(wanted, market)? {
                    return Ok(Some(order));
                }
                let open = self.api.read("/v2/ordersOpen", &[("market", market)])?;
                if let Some(order) = self.scan(&open, wanted, Some(market))?.found {
                    return Ok(Some(order));
                }
                vec![market.to_owned()]
            }
            None => {
                // Every open order, wherever it is, then the history of the markets known.
                let open = self.api.read("/v2/ordersOpen", &[])?;
                if let Some(order) = self.scan(&open, wanted, None)?.found {
                    return Ok(Some(order));
                }
                self.candidate_markets(MAX_MARKETS)
            }
        };
        for market in &markets {
            if let Some(order) = self.find_in_history(wanted, market, window_start)? {
                return Ok(Some(order));
            }
        }
        Ok(None)
    }

    /// `GET /order` by market and `clientOrderId` ("if both are set, `clientOrderId` wins"). An
    /// answer that names the order is the order. Bitvavo's "no such order" (240) is *not* an
    /// answer here: the code is documented as "does not exist or is no longer active", so an order
    /// that has finished may be reported absent, and the lists are read as well.
    fn find_directly(&self, wanted: &str, market: &str) -> Result<Option<LiveOrder>> {
        let value = match self.api.read(
            "/v2/order",
            &[("market", market), ("clientOrderId", wanted)],
        ) {
            Ok(value) => value,
            Err(error) if order_is_absent(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        // Whatever answered about another order proves nothing about this one.
        let ours = value
            .get("clientOrderId")
            .and_then(Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case(wanted));
        if !ours {
            return Ok(None);
        }
        let order = object_of::<OrderDto>(value)
            .as_ref()
            .and_then(|dto| order_from(dto, Some(market)))
            .ok_or_else(unreadable_listing)?;
        self.remember(&order);
        Ok(Some(order))
    }

    /// Reads a market's orders back, newest first, until the page that reaches `window_start` (the
    /// start of the time the order can have been made in, on Bitvavo's clock) or the end of the
    /// list. `None` only when all of that was read and the order is not in it.
    fn find_in_history(
        &self,
        wanted: &str,
        market: &str,
        window_start: i64,
    ) -> Result<Option<LiveOrder>> {
        let size = MAX_PAGE.to_string();
        let mut end: Option<i64> = None;
        for _ in 0..LOOKUP_PAGES {
            let end_text = end.map(|end| end.to_string());
            let mut query = vec![("market", market), ("limit", size.as_str())];
            if let Some(end) = end_text.as_deref() {
                query.push(("end", end));
            }
            let rows = self.api.read("/v2/orders", &query)?;
            let scan = self.scan(&rows, wanted, Some(market))?;
            if let Some(order) = scan.found {
                return Ok(Some(order));
            }
            // A page that was not full is the whole list; a page that reaches back to before the
            // order can have been made has read all it could be in.
            if scan.rows < MAX_PAGE as usize
                || scan.oldest.is_none_or(|oldest| oldest <= window_start)
            {
                return Ok(None);
            }
            let oldest = scan.oldest.unwrap_or_default();
            // One past the oldest row, so that a service that excludes its `end` still lists the
            // rows that share the oldest millisecond. A page that goes no further back than the
            // last is not progress.
            let next = oldest.saturating_add(1);
            if end.is_some_and(|end| next >= end) {
                return Err(unreadable_listing());
            }
            end = Some(next);
        }
        Err(BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Bitvavo lists too many orders in this market to look through them all. This order could not be confirmed.",
        ))
    }

    /// Looks through a list of orders for the one with this client id. A row that is ours but
    /// cannot be read, and a row whose client id cannot be told, are errors: nothing may be
    /// skipped past in a search whose "not here" is acted on.
    fn scan(&self, rows: &Value, wanted: &str, market: Option<&str>) -> Result<Scan> {
        let Some(rows) = rows.as_array() else {
            return Err(unreadable_listing());
        };
        let mut oldest: Option<i64> = None;
        for row in rows {
            let Some(object) = row.as_object() else {
                return Err(unreadable_listing());
            };
            let ours = match object.get("clientOrderId") {
                // An order without a client id was not placed by this crate, which always sends one.
                None | Some(Value::Null) => false,
                Some(Value::String(id)) => id.eq_ignore_ascii_case(wanted),
                Some(_) => return Err(unreadable_listing()),
            };
            if ours {
                let order = serde_json::from_value::<OrderDto>(row.clone())
                    .ok()
                    .and_then(|dto| order_from(&dto, market))
                    .ok_or_else(unreadable_listing)?;
                self.remember(&order);
                return Ok(Scan {
                    found: Some(order),
                    rows: rows.len(),
                    oldest,
                });
            }
            if let Some(created) = object
                .get("created")
                .and_then(|created| value_ms(&Some(created.clone())))
            {
                oldest = Some(oldest.map_or(created, |oldest| oldest.min(created)));
            }
        }
        Ok(Scan {
            found: None,
            rows: rows.len(),
            oldest,
        })
    }

    /// One market's page of its order history, for [`paging::page`]: the rows that can be read,
    /// and how far down the market is complete.
    fn history_read(
        &self,
        market: &str,
        frontier: Option<&Frontier>,
        size: usize,
        start: Option<i64>,
    ) -> Result<MarketRead<LiveOrder>> {
        let (size_text, end_text, start_text) = (
            size.to_string(),
            frontier.map(|f| f.end_param().to_string()),
            start.map(|start| start.to_string()),
        );
        let mut query = vec![("market", market), ("limit", size_text.as_str())];
        if let Some(end) = end_text.as_deref() {
            query.push(("end", end));
        }
        if let Some(start) = start_text.as_deref() {
            query.push(("start", start));
        }
        let rows = self.api.read("/v2/orders", &query)?;
        let raw = rows.as_array().cloned().unwrap_or_default();
        let mut listed = Vec::new();
        let mut oldest: Option<i64> = None;
        for row in raw.iter().cloned() {
            let Ok(dto) = serde_json::from_value::<OrderDto>(row) else {
                continue;
            };
            let Some(ts) = value_ms(&dto.created) else {
                continue;
            };
            oldest = Some(oldest.map_or(ts, |oldest| oldest.min(ts)));
            if let Some(order) = order_from(&dto, Some(market)) {
                self.remember(&order);
                listed.push(Listed {
                    ts,
                    key: order.id.as_str().to_owned(),
                    item: order,
                });
            }
        }
        let full = raw.len() >= size;
        Ok(MarketRead {
            rows: listed,
            // Nothing is older than the start asked for.
            more_below: oldest.filter(|oldest| full && start.is_none_or(|start| *oldest > start)),
        })
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let limit = page_size(filter.limit) as usize;
        let markets: Vec<String> = match &filter.product {
            Some(product) => vec![product.as_str().to_owned()],
            None => self.candidate_markets(MAX_MARKETS),
        };
        let start = filter.start_ms.filter(|start| *start > 0);
        // A window's `end` is not inclusive: the first page starts just before it.
        let frontier = cursor.and_then(Frontier::parse).or_else(|| {
            filter.end_ms.map(|end| Frontier {
                ts: end - 1,
                seen: std::collections::BTreeSet::new(),
            })
        });
        let (rows, next) = paging::page(frontier.as_ref(), limit, MAX_PAGE as usize, |f, size| {
            markets
                .iter()
                .map(|market| self.history_read(market, f, size, start))
                .collect()
        })?;
        let items = rows
            .into_iter()
            .map(|row| row.item)
            .filter(|order| {
                (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                    && filter.product.as_ref().is_none_or(|p| p == &order.product)
            })
            .collect();
        Ok(Page {
            items,
            next_cursor: next.map(|frontier| frontier.cursor()),
        })
    }

    /// The side of an order, as the connection has seen it, or else as Bitvavo says now.
    fn side_of(&self, order: &OrderId, lookups: &mut usize) -> Option<Side> {
        if let Some(side) = self.known_side(order) {
            return Some(side);
        }
        if *lookups >= MAX_SIDE_LOOKUPS {
            return None;
        }
        *lookups += 1;
        self.do_order(order).ok().map(|order| order.side)
    }

    /// One market's trades in the time a page asks about, for [`paging::page`]. `GET /v2/trades`
    /// answers no more than a day at a time, so a market that does not fill its page is complete
    /// down to the start of its window, and the next page is the window before it.
    fn trades_read(
        &self,
        market: &str,
        frontier: Option<&Frontier>,
        size: usize,
        floor: i64,
        now: i64,
        wanted_order: Option<&str>,
    ) -> Result<MarketRead<TradeDto>> {
        let end = frontier.map_or(now.saturating_add(1), Frontier::end_param);
        let start = end.saturating_sub(TRADE_WINDOW_MS).max(floor);
        let (size_text, start_text, end_text) =
            (size.to_string(), start.to_string(), end.to_string());
        let rows = self.api.read(
            "/v2/trades",
            &[
                ("market", market),
                ("limit", &size_text),
                ("start", &start_text),
                ("end", &end_text),
            ],
        )?;
        let raw = rows_of::<TradeDto>(rows.clone());
        let full = rows.as_array().map_or(0, Vec::len) >= size;
        let mut listed = Vec::new();
        let mut oldest: Option<i64> = None;
        for mut trade in raw {
            let Some(ts) = value_ms(&trade.timestamp) else {
                continue;
            };
            oldest = Some(oldest.map_or(ts, |oldest| oldest.min(ts)));
            if trade.market.is_empty() {
                trade.market = market.to_owned();
            }
            if wanted_order.is_some_and(|uuid| !trade.order_id.eq_ignore_ascii_case(uuid)) {
                continue;
            }
            listed.push(Listed {
                ts,
                key: format!("{market}:{}", trade.id),
                item: trade,
            });
        }
        let more_below = if full {
            oldest.filter(|oldest| *oldest > floor)
        } else {
            // Not full: this window is all there is down to its start; the day before it is next.
            (start > floor).then_some(start)
        };
        Ok(MarketRead {
            rows: listed,
            more_below,
        })
    }

    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let limit = page_size(filter.limit) as usize;
        let now = self.signer_now();
        let mut floor = filter
            .start_ms
            .unwrap_or_else(|| now - DEFAULT_LOOKBACK_DAYS * DAY_MS)
            .max(0);
        let (markets, wanted_order): (Vec<String>, Option<String>) = match &filter.order {
            Some(order) => {
                let Some((market, uuid)) = parse_id(order) else {
                    // Not an order Bitvavo listed: it has no fills.
                    return Ok(Page {
                        items: Vec::new(),
                        next_cursor: None,
                    });
                };
                // Nothing of an order is older than the order.
                if filter.start_ms.is_none()
                    && let Ok(read) = self.do_order(order)
                    && let Some(created) = read.created_ms
                {
                    floor = created.max(0);
                }
                (vec![market], Some(uuid))
            }
            None => match &filter.product {
                Some(product) => (vec![product.as_str().to_owned()], None),
                None => (self.candidate_markets(MAX_MARKETS), None),
            },
        };
        // A window's `end` is not inclusive: the first page starts just before it.
        let frontier = cursor.and_then(Frontier::parse).or_else(|| {
            filter.end_ms.map(|end| Frontier {
                ts: end - 1,
                seen: std::collections::BTreeSet::new(),
            })
        });
        let (rows, next) = paging::page(frontier.as_ref(), limit, MAX_PAGE as usize, |f, size| {
            markets
                .iter()
                .map(|market| {
                    self.trades_read(market, f, size, floor, now, wanted_order.as_deref())
                })
                .collect()
        })?;
        let mut lookups = 0;
        let mut items: Vec<LiveFill> = Vec::new();
        let mut sides: HashMap<String, Option<Side>> = HashMap::new();
        for Listed { item: trade, .. } in &rows {
            let Some(market) = mapping::symbol_of(&trade.market) else {
                continue;
            };
            let order = OrderId::new(compound_id(&market, &trade.order_id));
            // Our side is the order's. A trade's own `side` is the taker's, which is ours only
            // when we took: that is the fallback for an order that cannot be read.
            let side = *sides
                .entry(order.as_str().to_owned())
                .or_insert_with(|| self.side_of(&order, &mut lookups));
            let Some(side) = side.or_else(|| trade_side(trade)) else {
                continue;
            };
            if let Some(fill) = fill_from(trade, side) {
                items.push(fill);
            }
        }
        Ok(Page {
            items,
            next_cursor: next.map(|frontier| frontier.cursor()),
        })
    }

    fn signer_now(&self) -> i64 {
        self.server_now_ms()
    }

    /// Why an order cannot be changed here, before anything is read or sent.
    fn check_editable(order: &LiveOrder, change: &OrderChange) -> Result<()> {
        if !matches!(order.order_type, OrderType::Limit | OrderType::StopLimit) {
            return Err(BrokerError::unsupported(
                "Bitvavo orders are changed only when they are limit or stop-limit orders. Cancel this one and place a new one.",
            ));
        }
        if order.status != OrderStatus::Open {
            return Err(BrokerError::unsupported(
                "Bitvavo cannot change an order that is no longer working. Read it again.",
            ));
        }
        if !matches!(order.size, Some(OrderSize::Base(_))) {
            return Err(BrokerError::unsupported(
                "This order is sized in money, which Bitvavo does not change. Cancel it and place a new one.",
            ));
        }
        if change.stop_price.is_some() && order.order_type != OrderType::StopLimit {
            return Err(BrokerError::invalid(
                "A limit order has no stop price to change.",
            ));
        }
        if change.stop_price.is_some() && order.stop_triggered {
            return Err(BrokerError::unsupported(
                "Bitvavo changes a stop only until it has triggered.",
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
        let Some((market, uuid)) = parse_id(&order.id) else {
            return Err(BrokerError::invalid(
                "This is not an order that Bitvavo listed.",
            ));
        };
        let current_size = match order.size {
            Some(OrderSize::Base(size)) => Some(size),
            _ => None,
        };
        // Only what differs is sent: `amount` is the new *total* size.
        let size = change.size.filter(|size| Some(*size) != current_size);
        let price = change
            .price
            .filter(|price| Some(*price) != order.limit_price);
        let stop = change
            .stop_price
            .filter(|stop| Some(*stop) != order.stop_price);
        if size.is_none() && price.is_none() && stop.is_none() {
            return Err(BrokerError::invalid("That is how the order already is."));
        }
        let body = update_body(&market, &uuid, size, price, stop);
        let answer = self.api.change("/v2/order", &body)?;
        let unconfirmed = || {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Bitvavo accepted the change but did not say what became of the order. It must be read again.",
            )
        };
        let dto: OrderDto = object_of(answer).ok_or_else(unconfirmed)?;
        if !is_uuid(&dto.order_id) {
            return Err(unconfirmed());
        }
        // The order is changed in place and keeps its id; if Bitvavo ever answered with another,
        // that one is followed, so the new order (which may already have filled) is not missed.
        if !dto.order_id.eq_ignore_ascii_case(&uuid) {
            let id = OrderId::new(compound_id(&market, &dto.order_id));
            self.remember_placed(&id, &order.product, order.side);
            return Ok(EditOutcome::ReplacedAtomically(id));
        }
        // The next read of the order (or the stream) shows the new terms.
        Ok(EditOutcome::Native)
    }
}

fn issue_problem(issue: &EditIssue) -> Problem {
    match issue {
        EditIssue::PriceOffIncrement {
            increment,
            nearest_below,
        } => Problem {
            code: Some("PRICE_OFF_INCREMENT".to_owned()),
            text: format!(
                "The price must be a multiple of {}. The nearest below is {}.",
                increment.normalize(),
                nearest_below.normalize()
            ),
        },
        EditIssue::SizeOffIncrement { increment } => Problem {
            code: Some("SIZE_OFF_INCREMENT".to_owned()),
            text: format!("The size must be a multiple of {}.", increment.normalize()),
        },
        EditIssue::SizeBelowMinimum { minimum } => Problem {
            code: Some("SIZE_BELOW_MINIMUM".to_owned()),
            text: format!(
                "The size is below this market's minimum of {}.",
                minimum.normalize()
            ),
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
    use crate::model::types::ProductId;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn rates() -> Rates {
        Rates {
            maker: d("0.0015"),
            taker: d("0.0025"),
        }
    }

    fn limit(side: Side, price: &str, tif: TimeInForce, post_only: bool) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTC-EUR"),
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
        assert_eq!(resting.fees, Some(d("0.3")));
        assert_eq!(resting.total, Some(d("200.3")));
        let crossing = estimate(
            &limit(Side::Buy, "102", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(crossing.fees, Some(d("0.51")), "taker on 204");
        let selling = estimate(
            &limit(Side::Sell, "100", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(
            selling.total,
            Some(d("199.7")),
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
        assert_eq!(post.fees, Some(d("0.6")));
        let ioc = estimate(
            &limit(Side::Buy, "50", TimeInForce::ImmediateOrCancel, false),
            None,
            None,
            Some(&rates()),
        );
        assert_eq!(ioc.fees, Some(d("0.25")));
    }

    #[test]
    fn a_market_order_in_money_is_worked_out_at_the_best_price_and_missing_figures_stay_missing() {
        let market = estimate(
            &OrderDraft {
                product: ProductId::new("BTC-EUR"),
                side: Side::Buy,
                kind: OrderKind::Market {
                    size: OrderSize::Quote(d("100")),
                },
                approved: Default::default(),
                reduce_only: false,
            },
            None,
            Some(d("50")),
            Some(&rates()),
        );
        assert_eq!(market.base, Some(d("2")));
        assert_eq!(market.quote, Some(d("100")));
        assert_eq!(market.fees, Some(d("0.25")));
        let none = estimate(
            &limit(Side::Buy, "100", TimeInForce::GoodTilCancelled, false),
            None,
            None,
            None,
        );
        assert_eq!((none.fees, none.total), (None, None));
        assert_eq!(none.quote, Some(d("200")));
        let rebate = estimate(
            &limit(Side::Buy, "100", TimeInForce::GoodTilCancelled, true),
            None,
            None,
            Some(&Rates {
                maker: d("-0.0001"),
                taker: d("0.0025"),
            }),
        );
        assert_eq!(
            rebate.fees,
            Some(Decimal::ZERO),
            "a rebate is not a negative fee"
        );
    }

    #[test]
    fn page_sizes_are_bounded() {
        assert_eq!(page_size(0), DEFAULT_PAGE);
        assert_eq!(page_size(5000), MAX_PAGE);
        assert_eq!(page_size(7), 7);
    }
}
