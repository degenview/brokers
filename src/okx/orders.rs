//! Order operations on an OKX connection: preview, place, cancel, change, and reading orders and
//! fills.
//!
//! OKX finds, cancels and amends an order by market and number, so an order's id here is
//! `BTC-USDT:312269865356374016` (see [`super::mapping::compound_id`]). Lists that name no market
//! are read for the whole account, so nothing here needs to remember which markets were used.

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::amends;
use super::connection::{OkxConnection, Rates, rows_of};
use super::mapping::{
    client_id_matches, compound_id, fill_from, order_body, order_from, wire_client_id,
};
use super::wire::{FillDto, OrderDto, parse_ms};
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

/// The most OKX lists in one answer.
const MAX_PAGE: u32 = 100;
const DEFAULT_PAGE: u32 = 50;
const DAY_MS: i64 = 86_400_000;
/// `orders-history` holds the last 7 days; `orders-history-archive` the last 3 months.
const HISTORY_DAYS: i64 = 7;
/// `fills` holds the last 3 days; `fills-history` the last 3 months.
const FILLS_DAYS: i64 = 3;
/// OKX allows 4000 open orders; this many pages of 100 are read before a list is called too long.
const MAX_OPEN_PAGES: usize = 50;
/// How many pages of history a search for one order reads at most.
const MAX_SEARCH_PAGES: usize = 20;
/// How long an amend waits for OKX's answer on the stream before it is left to the order's own
/// state.
const AMEND_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// OKX's "order does not exist". Only this code says an order is absent: a bare 404 from a
/// gateway, a proxy or a moved endpoint says nothing about the order.
const NO_SUCH_ORDER: &str = "51603";
/// How far before an order's own time a lookup by client id starts, in milliseconds.
const LOOKBACK_MS: i64 = 120_000;

/// What an order is expected to come to, from the prices at hand. All of it an estimate: OKX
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
    // OKX charges a purchase's fee in the asset received and a sale's in the quote asset. The
    // total is the order's value with the fee on top of a buy and off a sale: an estimate.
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

/// Whether OKX itself said the order does not exist.
fn order_is_absent(error: &BrokerError) -> bool {
    error.kind == ErrorKind::NotFound && error.code.as_deref() == Some(NO_SUCH_ORDER)
}

fn page_size(asked: u32) -> u32 {
    if asked == 0 { DEFAULT_PAGE } else { asked }.clamp(1, MAX_PAGE)
}

/// A page cursor: which list it belongs to (`h` history, `a` archive, `f` fills, `g` fills
/// history) and OKX's own cursor in it.
fn split_cursor(cursor: Option<&str>) -> Option<(char, &str)> {
    let cursor = cursor.filter(|c| !c.is_empty())?;
    let (list, token) = cursor.split_once(':')?;
    let mut letters = list.chars();
    let first = letters.next()?;
    (letters.next().is_none() && !token.is_empty()).then_some((first, token))
}

fn join_cursor(list: char, token: &str) -> String {
    format!("{list}:{token}")
}

impl OkxConnection {
    /// OKX cannot check an order without placing it, so a preview is the figures worked out here
    /// from the best prices and the market's fee rates. The market's own rules are checked before
    /// (the model validates a draft against them) and by OKX when the order is sent.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        // An order that cannot be made at all (a stop order) is said so now, not when it is sent.
        order_body(draft, "cash", "preview")?;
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
        // Nothing is sent when the key or the account cannot trade, or under an id OKX would not
        // take: it could not be looked up either.
        if let Some(reason) = self.block_reason() {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                format!("{reason} Nothing was sent."),
            ));
        }
        let Some(wire_id) = wire_client_id(client_id.as_str()) else {
            return Err(BrokerError::invalid(
                "This order's id is not one OKX accepts. Nothing was sent.",
            ));
        };
        let body = order_body(draft, "cash", &wire_id)?;
        let ack = self.api.write("/api/v5/trade/order", &body)?;
        // OKX answered "accepted"; from here a reply without the order's number still means it may
        // have acted.
        let number = ack.ord_id.trim();
        if number.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "OKX accepted the order but did not say which one. It must be looked up.",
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
        let Some((inst_id, number)) = Self::parse_id(id) else {
            return Ok(CancelOutcome::Rejected(
                "This is not an order that OKX listed.".to_owned(),
            ));
        };
        let body = json!({"instId": inst_id, "ordId": number});
        match self.api.write("/api/v5/trade/cancel-order", &body) {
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
            Err(error) if order_is_absent(&error) => CancelOutcome::NotFound,
            Err(_) => CancelOutcome::Rejected(refusal.to_string()),
        }
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let Some((inst_id, number)) = Self::parse_id(id) else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that OKX listed.",
            ));
        };
        let rows = self.api.read(
            "/api/v5/trade/order",
            &[("instId", inst_id.as_str()), ("ordId", number.as_str())],
        )?;
        rows_of::<OrderDto>(rows)
            .iter()
            .find_map(order_from)
            .ok_or_else(|| BrokerError::new(ErrorKind::NotFound, "OKX has no such order."))
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let mut orders = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_OPEN_PAGES {
            let mut query = vec![("instType", "SPOT"), ("limit", "100")];
            if let Some(cursor) = &after {
                query.push(("after", cursor));
            }
            let rows = self.api.read("/api/v5/trade/orders-pending", &query)?;
            let count = rows.len();
            let page: Vec<OrderDto> = rows_of(rows);
            after = page.last().map(|dto| dto.ord_id.clone());
            orders.extend(page.iter().filter_map(order_from));
            if count < MAX_PAGE as usize || after.as_deref().is_none_or(str::is_empty) {
                return Ok(orders);
            }
        }
        // Better no list than one that quietly leaves orders out.
        Err(BrokerError::new(
            ErrorKind::Transient,
            "OKX has more open orders than can be read at once.",
        ))
    }

    /// The order placed under `client_id` in one market, asked of OKX directly.
    pub(super) fn do_find_in(
        &self,
        client_id: &ClientOrderId,
        product: &ProductId,
        _since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let Some(wire_id) = wire_client_id(client_id.as_str()) else {
            return Ok(None);
        };
        match self.api.read(
            "/api/v5/trade/order",
            &[("instId", product.as_str()), ("clOrdId", wire_id.as_str())],
        ) {
            Ok(rows) => Ok(rows_of::<OrderDto>(rows)
                .iter()
                .filter(|dto| client_id_matches(&dto.cl_ord_id, client_id.as_str()))
                .find_map(order_from)),
            // "Order does not exist": none was placed, or it was cancelled unfilled long ago. A
            // 404 without that code is no such answer: the order stays unconfirmed.
            Err(error) if order_is_absent(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The order placed under `client_id` in any market: among the open orders, else among the
    /// recent history. "No such order" is answered only when both were read to the end (or back
    /// past the time the order was sent) and neither has it.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let wanted = client_id.as_str();
        if wire_client_id(wanted).is_none() {
            return Ok(None);
        }
        if let Some(found) = self.do_open_orders()?.into_iter().find(|order| {
            order
                .client_id
                .as_ref()
                .is_some_and(|id| client_id_matches(id.as_str(), wanted))
        }) {
            return Ok(Some(found));
        }
        let horizon = since_ms - LOOKBACK_MS;
        let mut after: Option<String> = None;
        for _ in 0..MAX_SEARCH_PAGES {
            let mut query = vec![("instType", "SPOT"), ("limit", "100")];
            if let Some(cursor) = &after {
                query.push(("after", cursor));
            }
            let rows = self.api.read("/api/v5/trade/orders-history", &query)?;
            let count = rows.len();
            let page: Vec<OrderDto> = rows_of(rows);
            if let Some(found) = page
                .iter()
                .filter(|dto| client_id_matches(&dto.cl_ord_id, wanted))
                .find_map(order_from)
            {
                return Ok(Some(found));
            }
            let oldest = page.iter().map(|dto| parse_ms(&dto.c_time)).min();
            after = page.last().map(|dto| dto.ord_id.clone());
            // Newest first: once a page reaches back past the time of sending, nothing older can
            // be the order.
            if count < MAX_PAGE as usize
                || oldest.is_some_and(|time| time > 0 && time < horizon)
                || after.as_deref().is_none_or(str::is_empty)
            {
                return Ok(None);
            }
        }
        Err(BrokerError::new(
            ErrorKind::Transient,
            "OKX has too many recent orders to search for this one.",
        ))
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let now = self.clock.now_ms();
        let older = |ms: i64| now - ms > HISTORY_DAYS * DAY_MS;
        let (list, after) = match split_cursor(cursor) {
            Some((list @ ('h' | 'a'), token)) => (list, Some(token)),
            _ => {
                // The last 7 days are in the history; anything the range reaches beyond them is
                // read from the archive, which holds three months.
                let archive =
                    filter.start_ms.is_some_and(older) || filter.end_ms.is_some_and(older);
                (if archive { 'a' } else { 'h' }, None)
            }
        };
        let path = if list == 'a' {
            "/api/v5/trade/orders-history-archive"
        } else {
            "/api/v5/trade/orders-history"
        };
        let limit = page_size(filter.limit);
        let limit_text = limit.to_string();
        let begin = filter.start_ms.map(|ms| ms.max(0).to_string());
        let end = filter.end_ms.map(|ms| ms.max(0).to_string());
        let mut query: Vec<(&str, &str)> =
            vec![("instType", "SPOT"), ("limit", limit_text.as_str())];
        if let Some(product) = &filter.product {
            query.push(("instId", product.as_str()));
        }
        if let Some(after) = after {
            query.push(("after", after));
        }
        if let Some(begin) = &begin {
            query.push(("begin", begin));
        }
        if let Some(end) = &end {
            query.push(("end", end));
        }
        let rows = self.api.read(path, &query)?;
        let count = rows.len();
        let page: Vec<OrderDto> = rows_of(rows);
        let next_cursor = (count >= limit as usize)
            .then(|| page.last().map(|dto| dto.ord_id.as_str()))
            .flatten()
            .filter(|id| !id.is_empty())
            .map(|id| join_cursor(list, id));
        let items = page
            .iter()
            .filter_map(order_from)
            .filter(|order| {
                (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                    && filter.product.as_ref().is_none_or(|p| p == &order.product)
            })
            .collect();
        Ok(Page { items, next_cursor })
    }

    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let now = self.clock.now_ms();
        let (list, after) = match split_cursor(cursor) {
            Some((list @ ('f' | 'g'), token)) => (list, Some(token)),
            _ => {
                // The last 3 days are in `fills`; a range that reaches further back is read from
                // `fills-history`, which holds three months.
                let history = filter
                    .start_ms
                    .is_some_and(|ms| now - ms > FILLS_DAYS * DAY_MS);
                (if history { 'g' } else { 'f' }, None)
            }
        };
        let path = if list == 'g' {
            "/api/v5/trade/fills-history"
        } else {
            "/api/v5/trade/fills"
        };
        let limit = page_size(filter.limit);
        let limit_text = limit.to_string();
        let begin = filter.start_ms.map(|ms| ms.max(0).to_string());
        let end = filter.end_ms.map(|ms| ms.max(0).to_string());
        let order = match &filter.order {
            Some(id) => match Self::parse_id(id) {
                Some(parts) => Some(parts),
                // Not an order OKX listed: it has no fills.
                None => {
                    return Ok(Page {
                        items: Vec::new(),
                        next_cursor: None,
                    });
                }
            },
            None => None,
        };
        let mut query: Vec<(&str, &str)> =
            vec![("instType", "SPOT"), ("limit", limit_text.as_str())];
        if let Some((inst_id, number)) = &order {
            query.push(("instId", inst_id));
            query.push(("ordId", number));
        } else if let Some(product) = &filter.product {
            query.push(("instId", product.as_str()));
        }
        if let Some(after) = after {
            query.push(("after", after));
        }
        if let Some(begin) = &begin {
            query.push(("begin", begin));
        }
        if let Some(end) = &end {
            query.push(("end", end));
        }
        let rows = self.api.read(path, &query)?;
        let count = rows.len();
        let page: Vec<FillDto> = rows_of(rows);
        let next_cursor = (count >= limit as usize)
            .then(|| page.last().map(|dto| dto.bill_id.as_str()))
            .flatten()
            .filter(|id| !id.is_empty())
            .map(|id| join_cursor(list, id));
        let mut items: Vec<LiveFill> = page
            .iter()
            .filter_map(fill_from)
            .filter(|fill| filter.product.as_ref().is_none_or(|p| p == &fill.product))
            .collect();
        // Newest first by when the trade happened (not when it was recorded).
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(Page { items, next_cursor })
    }

    /// OKX accepted an amend and then refused it: said so with OKX's own reason. Never an
    /// `OutcomeUnknown`: the answer is certain, and the order is as it was (or cancelled, said so).
    fn amend_refusal(&self, code: &str, msg: &str, cancelled: bool) -> BrokerError {
        let named = super::api::classify(code, msg, false);
        let mut error = if matches!(named.kind, ErrorKind::OutcomeUnknown) {
            BrokerError::new(ErrorKind::Rejected, named.user_text.clone())
        } else {
            named
        };
        if cancelled {
            error.user_text = format!("{} OKX cancelled the order.", error.user_text);
        }
        self.api.clean(error)
    }

    /// Why an order cannot be changed in place here, before anything is read or sent.
    fn check_editable(order: &LiveOrder, change: &OrderChange) -> Result<()> {
        if order.order_type != OrderType::Limit {
            return Err(BrokerError::unsupported(
                "OKX orders are changed in place only when they are limit orders. Cancel this one and place a new one.",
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
        let Some((inst_id, number)) = Self::parse_id(&order.id) else {
            return Err(BrokerError::invalid(
                "This is not an order that OKX listed.",
            ));
        };
        let current_size = match order.size {
            Some(OrderSize::Base(size)) => Some(size),
            _ => None,
        };
        let mut body = serde_json::Map::new();
        body.insert("instId".into(), Value::String(inst_id));
        body.insert("ordId".into(), Value::String(number));
        // Only what differs is sent: `newSz` is the new *total* size, `newPx` the new price.
        if let Some(size) = change.size.filter(|size| Some(*size) != current_size) {
            body.insert("newSz".into(), Value::String(size.to_string()));
        }
        if let Some(price) = change
            .price
            .filter(|price| Some(*price) != order.limit_price)
        {
            body.insert("newPx".into(), Value::String(price.to_string()));
        }
        if body.len() == 2 {
            return Err(BrokerError::invalid("That is how the order already is."));
        }
        // A failed change leaves the order as it was: never cancelled because of one.
        body.insert("cxlOnFail".into(), Value::Bool(false));
        let req_id = request_id();
        body.insert("reqId".into(), Value::String(req_id.clone()));
        self.api
            .write("/api/v5/trade/amend-order", &Value::Object(body))?;
        // Accepted is not applied: OKX's answer comes on the `orders` channel, in the push that
        // carries this `reqId`. With the stream up it is waited for, so a refusal is reported
        // now and not found a minute later by a read. Without the stream, or when the answer is
        // slow, the order's own state says how it went.
        if self.amends.is_live() {
            match self.amends.wait(&req_id, AMEND_WAIT) {
                Some(amends::Result::Refused {
                    code,
                    msg,
                    cancelled,
                }) => return Err(self.amend_refusal(&code, &msg, cancelled)),
                Some(amends::Result::Applied) | None => {}
            }
        }
        Ok(EditOutcome::Native)
    }
}

/// A fresh id for an amend, so a push that answers it can be told from another's: `e` and 16 hex
/// digits (OKX takes up to 32 letters and digits).
fn request_id() -> String {
    let mut bytes = [0_u8; 8];
    // Never worse than a repeated id on the amend: it only labels a push.
    let _ = getrandom::fill(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("e{hex}")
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
        // OKX would treat the order as filled instead of changing it.
        EditIssue::SizeBelowFilled => Problem {
            code: Some("SIZE_BELOW_FILLED".to_owned()),
            text: "The size cannot be less than what has already filled; OKX would end the order as filled instead.".to_owned(),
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
            product: ProductId::new("BTC-USDT"),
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
        let market = estimate(
            &OrderDraft {
                product: ProductId::new("BTC-USDT"),
                side: Side::Buy,
                kind: OrderKind::Market {
                    size: OrderSize::Base(d("1")),
                },
                approved: Default::default(),
                reduce_only: false,
            },
            None,
            Some(d("101")),
            Some(&rates()),
        );
        assert_eq!(market.quote, Some(d("101")));
        assert_eq!(market.fees, Some(d("0.101")));
    }

    #[test]
    fn cursors_name_their_list_and_nothing_else_is_read_as_one() {
        assert_eq!(split_cursor(Some("h:123")), Some(('h', "123")));
        assert_eq!(join_cursor('a', "9"), "a:9");
        for bad in [
            None,
            Some(""),
            Some("123"),
            Some("hh:1"),
            Some("h:"),
            Some(":1"),
        ] {
            assert_eq!(split_cursor(bad), None, "{bad:?}");
        }
        assert_eq!(page_size(0), DEFAULT_PAGE);
        assert_eq!(page_size(500), MAX_PAGE);
        assert_eq!(page_size(7), 7);
    }

    #[test]
    fn an_amend_is_labelled_with_a_fresh_alphanumeric_id() {
        let (a, b) = (request_id(), request_id());
        assert_ne!(a, b);
        assert!(a.len() <= 32 && a.chars().all(|c| c.is_ascii_alphanumeric()));
    }
}
