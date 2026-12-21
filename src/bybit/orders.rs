//! Order operations on a Bybit connection: preview, place, cancel, change, and reading orders and
//! fills.
//!
//! Bybit finds, cancels and amends an order by market and number, so an order's id here is
//! `BTCUSDT:1321003749386327552` (see [`super::mapping::compound_id`]). Lists that name no market
//! are read for the whole spot category, so nothing here needs to remember which markets were used.

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::connection::{BybitConnection, Rates, decode};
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
        OrderKind::Market { .. } | OrderKind::StopLimit { .. } => Some(true),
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
        let body = json!({"category": "spot", "symbol": symbol, "orderId": number});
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

    /// The orders of one answer, and where the next page starts.
    fn read_orders(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<(Vec<OrderDto>, Option<String>)> {
        let list: OrderList = decode(self.api.read(path, query)?, "the orders")?;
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
        // The live list first (with the recent closed orders it keeps), then the history.
        for (path, extra) in [
            ("/v5/order/realtime", Some(("openOnly", "1"))),
            ("/v5/order/history", None),
        ] {
            let mut query = filter.to_vec();
            query.extend(extra);
            let (orders, _) = self.read_orders(path, &query)?;
            if let Some(order) = orders
                .iter()
                .filter(|dto| dto.order_id == number)
                .find_map(live_order)
            {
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
            let (page, next) = self.read_orders("/v5/order/realtime", &query)?;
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

    /// The order placed under `client_id`, in one market or in any: among the open and recent
    /// orders, else among the history. "No such order" is answered only when both were read to the
    /// end (or back past the time the order was sent) and neither has it.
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
        for (path, extra) in [
            ("/v5/order/realtime", Some(("openOnly", "1"))),
            ("/v5/order/history", None),
        ] {
            let mut cursor: Option<String> = None;
            for _ in 0..MAX_SEARCH_PAGES {
                let mut query = vec![
                    ("category", "spot"),
                    ("orderLinkId", wanted),
                    ("limit", "50"),
                ];
                query.extend(extra);
                if let Some(product) = product {
                    query.push(("symbol", product.as_str()));
                }
                if let Some(cursor) = &cursor {
                    query.push(("cursor", cursor));
                }
                let (page, next) = self.read_orders(path, &query)?;
                if let Some(found) = page
                    .iter()
                    .filter(|dto| dto.order_link_id == wanted)
                    .find_map(live_order)
                {
                    return Ok(Some(found));
                }
                let oldest = page.iter().map(|dto| parse_ms(&dto.created_time)).min();
                // Newest first: once a page reaches back past the time of sending, nothing older
                // can be the order.
                match next {
                    Some(next)
                        if !page.is_empty()
                            && !oldest.is_some_and(|time| time > 0 && time < horizon) =>
                    {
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
        let limit = page_size(filter.limit, MAX_ORDER_PAGE).to_string();
        // A classic account's spot history has no time range.
        let (start, end) = if self.unified {
            clamp_range(filter.start_ms, filter.end_ms)
        } else {
            (None, None)
        };
        let begin = start.map(|ms| ms.max(0).to_string());
        let finish = end.map(|ms| ms.max(0).to_string());
        let mut query = vec![("category", "spot"), ("limit", limit.as_str())];
        if let Some(product) = &filter.product {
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
        let (page, next_cursor) = self.read_orders("/v5/order/history", &query)?;
        let items = page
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
