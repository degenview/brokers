//! Order operations on a Bitget connection: preview, place, change, cancel, and reading orders and
//! fills.
//!
//! An order's id is Bitget's `orderId`. Order history and fills cover the last 90 days, at most 30
//! days at a time, so both are read in windows from the newest backwards; the page marker carries
//! the window and Bitget's own cursor. Bitget has no call that checks an order without placing it.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;

use super::connection::{BitgetConnection, Rates, decode, unreadable};
use super::mapping::{CATEGORY, fill_from, live_order, order_body, wire_client_id};
use super::wire::{FillDto, OrderDto, Paged};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::edit::{EditIssue, edit_issues};
use crate::model::orders::{
    CancelOutcome, CancelResult, EditOutcome, EditPreview, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder, Problem,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    OrderType, Side, TimeInForce,
};

const PLACE: &str = "/api/v3/trade/place-order";
const CANCEL: &str = "/api/v3/trade/cancel-order";
const MODIFY: &str = "/api/v3/trade/modify-order";
const ORDER_INFO: &str = "/api/v3/trade/order-info";
const OPEN_ORDERS: &str = "/api/v3/trade/unfilled-orders";
const HISTORY: &str = "/api/v3/trade/history-orders";
const FILLS: &str = "/api/v3/trade/fills";

/// The most Bitget lists in one page.
const MAX_PAGE: u32 = 100;
const DEFAULT_PAGE: u32 = 50;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// The longest range one history request may cover.
const WINDOW_MS: i64 = 30 * DAY_MS;
/// How far back Bitget keeps orders and fills.
const KEPT_MS: i64 = 90 * DAY_MS;
/// How many pages of one list are read at most.
const MAX_PAGES: u32 = 20;
/// How far before an order's own time a lookup by client id starts, in milliseconds.
const LOOKBACK_MS: i64 = 120_000;

/// What an order is expected to come to, from the prices at hand. All of it an estimate: Bitget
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

/// Where a walk through the 30-day windows stands: the end of the window being read and Bitget's
/// cursor inside it.
#[derive(Debug, Eq, PartialEq)]
struct Position {
    end: i64,
    cursor: String,
}

impl Position {
    fn parse(text: &str) -> Option<Self> {
        let (end, cursor) = text.split_once(':')?;
        Some(Self {
            end: end.parse().ok().filter(|end| *end > 0)?,
            cursor: cursor.to_owned(),
        })
    }

    fn text(&self) -> String {
        format!("{}:{}", self.end, self.cursor)
    }
}

/// One cancel or change needs the order's id as Bitget writes it.
fn number(id: &OrderId) -> Option<&str> {
    let id = id.as_str();
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then_some(id)
}

fn not_ours() -> BrokerError {
    BrokerError::new(
        ErrorKind::NotFound,
        "This is not an order that Bitget listed.",
    )
}

impl BitgetConnection {
    /// Bitget cannot check an order without placing it, so a preview is worked out here from the
    /// best prices and the market's fee rates.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        // An order that cannot be made at all is said so now, not when it is sent.
        order_body(draft, None)?;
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

    fn may_write(&self) -> Result<()> {
        match self.block_reason() {
            Some(reason) => Err(BrokerError::new(
                ErrorKind::Permission,
                format!("{reason} Nothing was sent."),
            )),
            None => Ok(()),
        }
    }

    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        // Nothing is sent when the key cannot trade, or under an id Bitget would not take: it could
        // not be looked up either.
        self.may_write()?;
        let Some(wire_id) = wire_client_id(client_id.as_str()) else {
            return Err(BrokerError::invalid(
                "This order's id is not one Bitget accepts. Nothing was sent.",
            ));
        };
        let body = order_body(draft, Some(&wire_id))?;
        let data = self.api.write(PLACE, &body)?;
        // Bitget answered "accepted"; a reply without the order's id still means it may have acted.
        let ack: OrderDto = serde_json::from_value(data).unwrap_or_default();
        let Some(id) = number(&OrderId::new(&ack.order_id)).map(str::to_owned) else {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Bitget accepted the order but did not say which one. It must be looked up.",
            ));
        };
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
        let Some(number) = number(id) else {
            return Ok(CancelOutcome::Rejected(not_ours().to_string()));
        };
        match self
            .api
            .write(CANCEL, &json!({"category": CATEGORY, "orderId": number}))
        {
            // Accepted is not cancelled: the order's own state says when it is.
            Ok(_) => Ok(CancelOutcome::Requested),
            // Not open: reading the order says why.
            Err(error)
                if matches!(
                    error.kind,
                    ErrorKind::NotFound | ErrorKind::Rejected | ErrorKind::Invalid
                ) =>
            {
                Ok(self.why_not_open(id, &error))
            }
            Err(error) => match error.kind {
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

    fn check_editable(order: &LiveOrder, change: &OrderChange) -> Result<()> {
        if order.order_type != OrderType::Limit {
            return Err(BrokerError::unsupported(
                "Bitget orders are changed in place only when they are limit orders. Cancel this one and place a new one.",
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
        self.may_write()?;
        let Some(number) = number(&order.id) else {
            return Err(BrokerError::invalid(not_ours().to_string()));
        };
        let current = match order.size {
            Some(OrderSize::Base(size)) => Some(size),
            _ => None,
        };
        let mut body = json!({
            "category": CATEGORY,
            "symbol": order.product.as_str(),
            "orderId": number,
            // A change Bitget cannot make leaves the order as it was.
            "autoCancel": "no",
        });
        // Only what differs is sent: `qty` is the new total size, `price` the new price.
        let size = change.size.filter(|size| Some(*size) != current);
        let price = change
            .price
            .filter(|price| Some(*price) != order.limit_price);
        if size.is_none() && price.is_none() {
            return Err(BrokerError::invalid("That is how the order already is."));
        }
        if let Some(size) = size {
            body["qty"] = Value::String(size.to_string());
        }
        if let Some(price) = price {
            body["price"] = Value::String(price.to_string());
        }
        self.api.write(MODIFY, &body)?;
        Ok(EditOutcome::Native)
    }

    /// One order by `orderId` or `clientOid`. An answer with no order in it is "not there".
    fn order_info(&self, name: &str, value: &str) -> Result<OrderDto> {
        let data = self.api.read(ORDER_INFO, &[(name, value)])?;
        if data.is_null() {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "Bitget says that order is not there (any more).",
            ));
        }
        decode(data, "an order")
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let number = number(id).ok_or_else(not_ours)?;
        let dto = self.order_info("orderId", number)?;
        live_order(&dto).ok_or_else(|| unreadable("an order"))
    }

    fn page<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<Paged<T>> {
        decode(self.api.read(path, query)?, "the list")
    }

    /// Every open spot order, page by page.
    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        Ok(self.open_rows()?.iter().filter_map(live_order).collect())
    }

    /// The open orders as Bitget sent them, readable or not.
    fn open_rows(&self) -> Result<Vec<OrderDto>> {
        let size = MAX_PAGE.to_string();
        let mut orders = Vec::new();
        let mut cursor = String::new();
        for _ in 0..MAX_PAGES {
            let mut query = vec![("category", CATEGORY), ("limit", size.as_str())];
            if !cursor.is_empty() {
                query.push(("cursor", &cursor));
            }
            let page: Paged<OrderDto> = self.page(OPEN_ORDERS, &query)?;
            let rows = page.list.len();
            orders.extend(page.list);
            if !more(rows, MAX_PAGE, &page.cursor, &cursor) {
                return Ok(orders);
            }
            cursor = page.cursor;
        }
        Err(BrokerError::new(
            ErrorKind::Transient,
            "Bitget listed more open orders than can be read.",
        ))
    }

    /// One page of history (orders or fills) between `start` and `end`, newest first: at most
    /// `size` rows, from the window `position` stands in. Empty windows are passed over. The second
    /// value is where the next page starts.
    fn window_page<T: DeserializeOwned>(
        &self,
        path: &str,
        extra: &[(&str, &str)],
        start: i64,
        size: u32,
        mut position: Position,
    ) -> Result<(Vec<T>, Option<Position>)> {
        let limit = size.to_string();
        loop {
            let from = (position.end - WINDOW_MS + 1).max(start);
            if from > position.end {
                return Ok((Vec::new(), None));
            }
            let (from_text, end_text) = (from.to_string(), position.end.to_string());
            let mut query = vec![
                ("category", CATEGORY),
                ("limit", limit.as_str()),
                ("startTime", from_text.as_str()),
                ("endTime", end_text.as_str()),
            ];
            query.extend_from_slice(extra);
            if !position.cursor.is_empty() {
                query.push(("cursor", &position.cursor));
            }
            let page: Paged<T> = self.page(path, &query)?;
            let next = if more(page.list.len(), size, &page.cursor, &position.cursor) {
                Some(Position {
                    end: position.end,
                    cursor: page.cursor,
                })
            } else {
                (from > start).then(|| Position {
                    end: from - 1,
                    cursor: String::new(),
                })
            };
            match next {
                Some(next) if page.list.is_empty() => position = next,
                next => return Ok((page.list, next)),
            }
        }
    }

    /// The time range a request for history covers, and where it starts reading.
    fn range(
        &self,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        cursor: Option<&str>,
    ) -> Result<(i64, Position)> {
        let now = self.api.signer().server_now_ms();
        // A minute inside what Bitget keeps, so a slow request is not refused.
        let oldest = now - KEPT_MS + 60_000;
        let start = start_ms.map_or(oldest, |ms| ms.max(oldest));
        let position = match cursor.filter(|c| !c.is_empty()) {
            Some(text) => Position::parse(text).ok_or_else(|| {
                BrokerError::invalid("That page marker does not belong to this list.")
            })?,
            None => Position {
                end: end_ms.map_or(now, |ms| ms.min(now)),
                cursor: String::new(),
            },
        };
        Ok((start, position))
    }

    /// The order placed under `client_id`. Asked for by the id first; when that finds nothing, the
    /// open orders and the history since the order was sent are read too. "No such order" is
    /// answered only when every list was read to the end and none has it.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let Some(wire) = wire_client_id(client_id.as_str()) else {
            return Ok(None);
        };
        match self.order_info("clientOid", &wire) {
            Ok(dto) if dto.client_oid == wire => {
                return live_order(&dto)
                    .map(Some)
                    .ok_or_else(|| unreadable("an order"));
            }
            Ok(_) => {}
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // A row with this id that cannot be read is still the order: never "not there".
        if let Some(dto) = self.open_rows()?.iter().find(|dto| dto.client_oid == wire) {
            return live_order(dto)
                .map(Some)
                .ok_or_else(|| unreadable("an order"));
        }
        // `since_ms` is this computer's time; the history is asked in Bitget's, which may differ.
        let skew = self.api.signer().server_now_ms() - self.clock.now_ms();
        let since = since_ms.saturating_add(skew).saturating_sub(LOOKBACK_MS);
        let (start, mut position) = self.range(Some(since), None, None)?;
        for _ in 0..MAX_PAGES {
            let (rows, next) =
                self.window_page::<OrderDto>(HISTORY, &[], start, MAX_PAGE, position)?;
            if let Some(dto) = rows.iter().find(|dto| dto.client_oid == wire) {
                return live_order(dto)
                    .map(Some)
                    .ok_or_else(|| unreadable("an order"));
            }
            match next {
                Some(next) => position = next,
                None => return Ok(None),
            }
        }
        // Better no answer than "not there" from a list not read to its end.
        Err(BrokerError::new(
            ErrorKind::Transient,
            "Bitget has too many orders to search for this one.",
        ))
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let (start, position) = self.range(filter.start_ms, filter.end_ms, cursor)?;
        let symbol: Vec<(&str, &str)> = filter
            .product
            .as_ref()
            .map(|p| ("symbol", p.as_str()))
            .into_iter()
            .collect();
        let (rows, next) = self.window_page::<OrderDto>(
            HISTORY,
            &symbol,
            start,
            page_size(filter.limit),
            position,
        )?;
        let items = rows
            .iter()
            .filter_map(live_order)
            .filter(|order| {
                (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                    && filter.product.as_ref().is_none_or(|p| p == &order.product)
            })
            .collect();
        Ok(Page {
            items,
            next_cursor: next.map(|position| position.text()),
        })
    }

    /// Trades, newest first.
    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let order = match &filter.order {
            Some(id) => match number(id) {
                Some(number) => Some(number.to_owned()),
                // Not an order Bitget listed: it has no fills.
                None => {
                    return Ok(Page {
                        items: Vec::new(),
                        next_cursor: None,
                    });
                }
            },
            None => None,
        };
        let (start, position) = self.range(filter.start_ms, filter.end_ms, cursor)?;
        let extra: Vec<(&str, &str)> = order
            .as_deref()
            .map(|number| ("orderId", number))
            .into_iter()
            .collect();
        let (rows, next) =
            self.window_page::<FillDto>(FILLS, &extra, start, page_size(filter.limit), position)?;
        // Each market is looked up once a page: one that cannot be found is not asked about again
        // for every trade in it.
        let mut listings = HashMap::new();
        let mut items: Vec<LiveFill> = rows
            .iter()
            .filter(|dto| {
                filter
                    .product
                    .as_ref()
                    .is_none_or(|p| p.as_str() == dto.symbol)
            })
            .filter_map(|dto| {
                let listing = listings
                    .entry(dto.symbol.clone())
                    .or_insert_with(|| self.listing_of(&dto.symbol));
                fill_from(
                    dto,
                    listing.as_ref().map(|l| l.base.as_str()),
                    listing.as_ref().map(|l| l.quote.as_str()),
                )
            })
            .collect();
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(Page {
            items,
            next_cursor: next.map(|position| position.text()),
        })
    }
}

/// Whether the page just read is followed by another in the same list: it was full and Bitget gave a
/// cursor that moves on.
fn more(rows: usize, size: u32, cursor: &str, asked: &str) -> bool {
    rows >= usize::try_from(size).unwrap_or(usize::MAX) && !cursor.is_empty() && cursor != asked
}

fn issue_problem(issue: &EditIssue) -> Problem {
    let (code, text) = match issue {
        EditIssue::PriceOffIncrement {
            increment,
            nearest_below,
        } => (
            "PRICE_OFF_INCREMENT",
            format!(
                "The price must be a multiple of {increment}. The nearest below is {nearest_below}."
            ),
        ),
        EditIssue::SizeOffIncrement { increment } => (
            "SIZE_OFF_INCREMENT",
            format!("The size must be a multiple of {increment}."),
        ),
        EditIssue::SizeBelowMinimum { minimum } => (
            "SIZE_BELOW_MINIMUM",
            format!("The size is below this market's minimum of {minimum}."),
        ),
        EditIssue::SizeBelowFilled => (
            "SIZE_BELOW_FILLED",
            "The size cannot be less than what has already filled.".to_owned(),
        ),
    };
    Problem {
        code: Some(code.to_owned()),
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_marker_carries_the_window_and_bitgets_cursor() {
        let position = Position {
            end: 17,
            cursor: "99".to_owned(),
        };
        assert_eq!(Position::parse(&position.text()), Some(position));
        for bad in ["", "17", "0:1", "x:1"] {
            assert_eq!(Position::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_list_goes_on_only_when_full_with_a_new_cursor() {
        assert!(more(100, 100, "5", ""));
        assert!(!more(99, 100, "5", ""));
        assert!(!more(100, 100, "", ""));
        assert!(!more(100, 100, "5", "5"));
    }
}
