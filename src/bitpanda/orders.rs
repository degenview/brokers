//! Order operations on a Fusion connection: preview, place, cancel, and reading orders and fills.
//!
//! Fusion has no preview: one is worked out from the order book and the account's fee tier, the
//! way Fusion's own documentation says to estimate a cost.

use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;

use super::api::{self, MAX_PAGE};
use super::connection::{BitpandaConnection, lock, rows_of, unreadable};
use super::mapping::{fill_from, order_body, order_from};
use super::wire::{LevelDto, OrderDto, TradeDto, decimal};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::{
    CancelOutcome, CancelResult, FillFilter, HistoryFilter, OrderPreview, Page, PlacedOrder,
    Problem,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    ProductSpec, Side,
};

const DEFAULT_PAGE: u32 = 100;
const PAGE_LIMIT: u32 = 1000;
/// The most levels a preview walks.
const BOOK_DEPTH: &str = "100";
const ESTIMATE_NOTE: &str = "Bitpanda has no order preview. These figures are an estimate from \
                             its order book, which is indicative.";

fn problem(text: impl Into<String>) -> Problem {
    Problem {
        code: None,
        text: text.into(),
    }
}

/// An order's id goes into a path, so it must be nothing but a UUID.
fn path_safe(id: &OrderId) -> Result<&str> {
    let text = id.as_str();
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then_some(text)
        .ok_or_else(|| {
            BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that Bitpanda listed.",
            )
        })
}

/// The places a fee, charged in the quote asset, is rounded to: the cent for money, and the
/// pair's own steps where those are finer, as they are when the quote asset is a coin.
fn fee_places(spec: &ProductSpec) -> u32 {
    if spec.quote_increment > Decimal::ZERO {
        spec.quote_increment.normalize().scale().max(2)
    } else {
        8
    }
}

fn seconds(ms: i64) -> String {
    ms.div_euclid(1000).to_string()
}

/// The size and value of a market order of `size` against `levels`, best first. `None` when the
/// levels do not cover it.
fn walk(levels: &[LevelDto], size: OrderSize) -> Option<(Decimal, Decimal)> {
    let (mut base, mut value) = (Decimal::ZERO, Decimal::ZERO);
    for level in levels {
        let (Some(price), Some(quantity)) = (decimal(&level.price), decimal(&level.quantity))
        else {
            continue;
        };
        if price <= Decimal::ZERO {
            continue;
        }
        let left = match size {
            OrderSize::Base(wanted) => wanted - base,
            OrderSize::Quote(wanted) => (wanted - value) / price,
        };
        let take = left.min(quantity);
        base += take;
        value += take * price;
        if take == left {
            return Some(match size {
                OrderSize::Base(wanted) => (wanted, value),
                OrderSize::Quote(wanted) => (base, wanted),
            });
        }
    }
    None
}

impl BitpandaConnection {
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        // What cannot be written for Fusion cannot be placed: say so before asking anything.
        if let Err(error) = order_body(draft) {
            return Ok(OrderPreview {
                problems: vec![problem(error.user_text)],
                ..OrderPreview::default()
            });
        }
        let spec = self.product(&draft.product)?;
        let book = self.book(&draft.product, BOOK_DEPTH)?;
        let quote = self.quote_of(&book);
        let mut problems = Vec::new();
        let mut warnings = vec![ESTIMATE_NOTE.to_owned()];

        let (size, value, average) = match draft.kind {
            OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
            OrderKind::Market { size } => {
                let levels = match draft.side {
                    Side::Buy => &book.asks,
                    Side::Sell => &book.bids,
                };
                let (base, value) = walk(levels, size).ok_or_else(|| {
                    BrokerError::new(
                        ErrorKind::Invalid,
                        "The order book does not show enough to estimate this order.",
                    )
                })?;
                let average = (base > Decimal::ZERO).then(|| (value / base).normalize());
                (base, value, average)
            }
            OrderKind::Limit {
                base_size, price, ..
            }
            | OrderKind::StopLimit {
                base_size,
                limit_price: price,
                ..
            } => (base_size, base_size * price, None),
        };
        if let OrderKind::StopLimit { stop_price, .. } = draft.kind
            && let (Some(bid), Some(ask)) = (quote.bid, quote.ask)
        {
            let mid = (bid + ask) / Decimal::TWO;
            let wrong = match draft.side {
                Side::Buy => stop_price <= mid,
                Side::Sell => stop_price >= mid,
            };
            if wrong {
                problems.push(problem(
                    "Here a buy stop must be above the price and a sell stop below it.",
                ));
            }
        }
        if spec.quote_min > Decimal::ZERO && value < spec.quote_min {
            problems.push(problem(format!(
                "Bitpanda takes orders of at least {} {}.",
                spec.quote_min.normalize(),
                spec.quote
            )));
        }
        if spec.quote_max.is_some_and(|most| value > most) {
            problems.push(problem(format!(
                "The order is above Bitpanda's largest for this market, in {}.",
                spec.quote
            )));
        }
        // The fee is charged on top, rounded up here as Fusion's own estimate does.
        let places = fee_places(&spec);
        let fee = self
            .account()?
            .current_tier
            .and_then(|tier| decimal(&tier.fee))
            .map(|rate| {
                (value * rate).round_dp_with_strategy(places, RoundingStrategy::AwayFromZero)
            });
        let total = match draft.side {
            Side::Buy => value + fee.unwrap_or(Decimal::ZERO),
            Side::Sell => value - fee.unwrap_or(Decimal::ZERO),
        };
        let (asset, needed) = match draft.side {
            Side::Buy => (&spec.quote, total),
            Side::Sell => (&spec.base, size),
        };
        let available: Decimal = self
            .balances()?
            .iter()
            .filter(|balance| &balance.asset == asset)
            .map(|balance| balance.available)
            .sum();
        if available < needed {
            problems.push(problem(format!(
                "Not enough {asset}: {} needed, {} available.",
                needed.normalize(),
                available.normalize()
            )));
        }
        if draft.side == Side::Buy && problems.is_empty() {
            warnings.push(
                "Bitpanda holds back a little more than the total for the fee until the order ends."
                    .to_owned(),
            );
        }
        Ok(OrderPreview {
            order_total: Some(total.normalize()),
            fees: fee.map(|fee| fee.normalize()),
            base_size: Some(size.normalize()),
            quote_size: Some(value.normalize()),
            best_bid: quote.bid,
            best_ask: quote.ask,
            estimated_average_price: average,
            slippage: None,
            problems,
            warnings,
            worst_price: None,
            position: None,
        })
    }

    /// Sends the order once. Any answer that does not name the order leaves it unknown.
    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        let body = order_body(draft)?;
        let answer = self.api.place(&body)?;
        let id = answer
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Bitpanda answered without naming the order. It may have been placed.",
                )
            })?;
        lock(&self.claimed).insert(id.to_owned(), client_id.clone());
        Ok(PlacedOrder {
            order_id: OrderId::new(id),
            product: draft.product.clone(),
            side: draft.side,
        })
    }

    pub(super) fn do_cancel(&self, orders: &[OrderId]) -> Result<Vec<CancelResult>> {
        let mut results = Vec::with_capacity(orders.len());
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
                        CancelOutcome::Rejected(error.user_text)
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

    fn cancel_one(&self, id: &OrderId) -> Result<CancelOutcome> {
        match self.api.cancel(path_safe(id)?) {
            // Accepted is not cancelled: the order's own state says when it is.
            Ok(()) => Ok(CancelOutcome::Requested),
            Err(error) => match error.kind {
                // A finished order is answered 409, which a write reads as unknown; so does a lost
                // reply. Reading the order says which.
                ErrorKind::OutcomeUnknown
                | ErrorKind::Rejected
                | ErrorKind::Invalid
                | ErrorKind::NotFound => Ok(match self.do_order(id) {
                    Ok(order) if order.status == OrderStatus::Filled => {
                        CancelOutcome::AlreadyFilled
                    }
                    Ok(order) if order.status.is_terminal() => CancelOutcome::NotFound,
                    Err(read) if read.kind == ErrorKind::NotFound => CancelOutcome::NotFound,
                    _ if error.kind == ErrorKind::OutcomeUnknown => {
                        CancelOutcome::Unknown(error.user_text)
                    }
                    _ => CancelOutcome::Rejected(error.user_text),
                }),
                _ => Err(error),
            },
        }
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let path = format!("{}/{}", api::ORDERS, path_safe(id)?);
        serde_json::from_value::<OrderDto>(self.api.read(&path, &[])?)
            .ok()
            .as_ref()
            .and_then(order_from)
            .ok_or_else(|| unreadable("an order"))
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let rows = self
            .api
            .list(api::ORDERS, &[("status", "open"), ("limit", MAX_PAGE)])?;
        Ok(rows_of::<OrderDto>(rows)
            .iter()
            .filter_map(order_from)
            .collect())
    }

    pub(super) fn do_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let limit = page_size(filter.limit);
        let start = filter.start_ms.map(seconds);
        let end = filter.end_ms.map(seconds);
        let mut query = vec![("status", "closed"), ("limit", limit.as_str())];
        if let Some(product) = &filter.product {
            query.push(("pair", product.as_str()));
        }
        if let Some(start) = &start {
            query.push(("startTime", start));
        }
        if let Some(end) = &end {
            query.push(("endTime", end));
        }
        let (rows, next_cursor) = self.api.page(api::ORDERS, &query, cursor)?;
        let items = rows_of::<OrderDto>(rows)
            .iter()
            .filter_map(order_from)
            .filter(|order| filter.statuses.is_empty() || filter.statuses.contains(&order.status))
            .collect();
        Ok(Page { items, next_cursor })
    }

    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let limit = page_size(filter.limit);
        let start = filter.start_ms.map(seconds);
        // Whole seconds: the end is rounded up, and the exact bound applied below.
        let end = filter.end_ms.map(|ms| seconds(ms.saturating_add(999)));
        let mut query = vec![("limit", limit.as_str())];
        if let Some(product) = &filter.product {
            query.push(("pair", product.as_str()));
        }
        if let Some(order) = &filter.order {
            query.push(("orderId", path_safe(order)?));
        }
        if let Some(start) = &start {
            query.push(("startTime", start));
        }
        if let Some(end) = &end {
            query.push(("endTime", end));
        }
        let (rows, next_cursor) = self.api.page(api::TRADES, &query, cursor)?;
        let items = rows_of::<TradeDto>(rows)
            .iter()
            .filter_map(fill_from)
            .filter(|fill| filter.start_ms.is_none_or(|from| fill.time_ms >= from))
            .filter(|fill| filter.end_ms.is_none_or(|to| fill.time_ms <= to))
            .collect();
        Ok(Page { items, next_cursor })
    }
}

fn page_size(asked: u32) -> String {
    match asked {
        0 => DEFAULT_PAGE,
        asked => asked.min(PAGE_LIMIT),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn levels() -> Vec<LevelDto> {
        serde_json::from_value(json!([
            {"price": "100", "quantity": "1"},
            {"price": "110", "quantity": "2"},
        ]))
        .unwrap()
    }

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn a_market_order_is_walked_down_the_book() {
        assert_eq!(
            walk(&levels(), OrderSize::Base(d("2"))),
            Some((d("2"), d("210")))
        );
        assert_eq!(
            walk(&levels(), OrderSize::Quote(d("155"))),
            Some((d("1.5"), d("155")))
        );
        assert_eq!(walk(&levels(), OrderSize::Base(d("4"))), None);
    }
}
