//! Order operations on a Robinhood connection: preview, place, cancel, and reading orders and
//! fills.
//!
//! Robinhood has no preview and no list of fills: a preview is worked out from its estimated
//! price, and fills are the executions inside each order.

use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

use super::api::{self, Tier};
use super::connection::{RobinhoodConnection, lock, rows_of, unreadable};
use super::mapping::{order_body, order_from};
use super::wire::{OrderDto, QuoteDto, decimal, iso_time, time_ms};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::{
    CancelOutcome, CancelResult, FillFilter, HistoryFilter, OrderPreview, Page, PlacedOrder,
    Problem,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderStatus, ProductId,
    Side,
};
use crate::model::validate::funds_shortfall;

const DAY_MS: i64 = 86_400_000;
/// How far back the open orders are looked for beyond those Robinhood lists by state: an order in
/// a state its filter cannot name (partly filled) is found if it changed within this.
const RECENT_MS: i64 = 7 * DAY_MS;
/// How far back a list of fills with no start reaches.
const FILLS_LOOKBACK_MS: i64 = 30 * DAY_MS;
/// How far before an order's own time a lookup by client id starts, for a computer whose clock is
/// ahead of Robinhood's.
const LOOKUP_SKEW_MS: i64 = 5 * 60 * 1000;
const DEFAULT_PAGE: u32 = 50;
const MAX_PAGE: u32 = 100;
/// The estimate Robinhood gives is the only preview there is.
const ESTIMATE_NOTE: &str =
    "Robinhood has no order preview. These figures are an estimate from its current price.";
const SPREAD_NOTE: &str = "The price includes Robinhood's spread.";

fn problem(text: impl Into<String>) -> Problem {
    Problem {
        code: None,
        text: text.into(),
    }
}

/// An order's id goes into a signed address, so it must be nothing but a UUID.
fn path_safe(id: &OrderId) -> Result<&str> {
    let text = id.as_str();
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then_some(text)
        .ok_or_else(|| {
            BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that Robinhood listed.",
            )
        })
}

impl RobinhoodConnection {
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        // What cannot be written for Robinhood cannot be placed: say so before asking anything.
        if let Err(error) = order_body(draft, &ClientOrderId::new("preview")) {
            return Ok(OrderPreview {
                problems: vec![problem(error.user_text)],
                ..OrderPreview::default()
            });
        }
        let size = draft
            .base_size()
            .ok_or_else(|| BrokerError::invalid("Enter the size in the asset."))?;
        let spec = self.product(&draft.product)?;
        let (side, book) = match draft.side {
            Side::Buy => ("ask", "ask"),
            Side::Sell => ("bid", "bid"),
        };
        let amount = size.normalize().to_string();
        let answer = self.api.read(
            self.tier.estimate(),
            &[
                ("symbol", draft.product.as_str()),
                ("side", side),
                ("quantity", &amount),
            ],
        )?;
        let row = answer
            .get("results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|row| serde_json::from_value::<QuoteDto>(row.clone()).ok())
            .ok_or_else(|| unreadable("an estimate"))?;
        let market = decimal(if book == "ask" { &row.ask } else { &row.bid })
            .ok_or_else(|| unreadable("an estimate"))?;
        let price = draft.working_price().unwrap_or(market);
        let value = price * size;
        let fee = match self.tier {
            Tier::Fee => decimal(&row.fee_ratio).map(|ratio| (value * ratio).round_dp(2)),
            Tier::Spread => None,
        };
        let total = match draft.side {
            Side::Buy => value + fee.unwrap_or(Decimal::ZERO),
            Side::Sell => value - fee.unwrap_or(Decimal::ZERO),
        };

        let mut problems = Vec::new();
        if draft.side == Side::Buy && lock(&self.sell_only).contains(draft.product.as_str()) {
            problems.push(problem("This market only accepts sales right now."));
        }
        if let Some(short) = funds_shortfall(&spec, draft, &self.balances()?, Some(market)) {
            problems.push(problem(format!(
                "Not enough {}: {} needed, {} available.",
                short.asset,
                short.needed.normalize(),
                short.available.normalize()
            )));
        }
        let quote = self.quote(&draft.product)?;
        let mut warnings = vec![ESTIMATE_NOTE.to_owned()];
        if self.tier == Tier::Spread {
            warnings.push(SPREAD_NOTE.to_owned());
        }
        Ok(OrderPreview {
            order_total: Some(total),
            fees: fee,
            base_size: Some(size),
            quote_size: Some(value),
            best_bid: quote.bid,
            best_ask: quote.ask,
            estimated_average_price: matches!(draft.kind, OrderKind::Market { .. })
                .then_some(market),
            slippage: None,
            problems,
            warnings,
        })
    }

    /// Sends the order once. Any answer that does not name the order leaves it unknown.
    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        let body = order_body(draft, client_id)?;
        let answer = self.api.place(&self.tier.place(&self.account), &body)?;
        let id = answer
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Robinhood answered without naming the order. It may have been placed.",
                )
            })?;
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
        let path = self.tier.cancel(path_safe(id)?);
        match self.api.cancel(&path) {
            // Accepted is not cancelled: the order's own state says when it is.
            Ok(()) => Ok(CancelOutcome::Requested),
            Err(error) => match error.kind {
                ErrorKind::OutcomeUnknown => Ok(CancelOutcome::Unknown(error.user_text)),
                // "Not open" or "not there": reading the order says which.
                ErrorKind::Rejected | ErrorKind::Invalid | ErrorKind::NotFound => {
                    Ok(match self.do_order(id) {
                        Ok(order) if order.status == OrderStatus::Filled => {
                            CancelOutcome::AlreadyFilled
                        }
                        Ok(order) if order.status.is_terminal() => CancelOutcome::NotFound,
                        Err(read) if read.kind == ErrorKind::NotFound => CancelOutcome::NotFound,
                        _ => CancelOutcome::Rejected(error.user_text),
                    })
                }
                _ => Err(error),
            },
        }
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let path = format!("{}{}/", api::ORDERS, path_safe(id)?);
        let answer = self.api.read(&path, &[("account_number", &self.account)])?;
        serde_json::from_value::<OrderDto>(answer)
            .ok()
            .as_ref()
            .and_then(order_from)
            .ok_or_else(|| unreadable("an order"))
    }

    fn orders_where(&self, filter: &[(&str, &str)]) -> Result<Vec<OrderDto>> {
        let mut query = vec![("account_number", self.account.as_str())];
        query.extend_from_slice(filter);
        Ok(rows_of(self.api.list(api::ORDERS, &query)?))
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let recent = iso_time(self.clock.now_ms() - RECENT_MS);
        let filters: [[(&str, &str); 1]; 3] = [
            [("state", "open")],
            [("state", "pending")],
            [("updated_at_start", &recent)],
        ];
        let mut open = BTreeMap::new();
        for filter in &filters {
            for row in self.orders_where(filter)? {
                let Some(order) = order_from(&row) else {
                    continue;
                };
                // The last read wins, so one that finished between two reads is not left open.
                open.insert(order.id.as_str().to_owned(), order);
            }
        }
        Ok(open
            .into_values()
            .filter(|order| order.status.is_working())
            .collect())
    }

    pub(super) fn do_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let limit = match filter.limit {
            0 => DEFAULT_PAGE,
            limit => limit.min(MAX_PAGE),
        }
        .to_string();
        let start = filter.start_ms.map(iso_time);
        let end = filter.end_ms.map(iso_time);
        let mut query = vec![("account_number", self.account.as_str()), ("limit", &limit)];
        if let Some(product) = &filter.product {
            query.push(("symbol", product.as_str()));
        }
        if let Some(start) = &start {
            query.push(("created_at_start", start));
        }
        if let Some(end) = &end {
            query.push(("created_at_end", end));
        }
        let (rows, next_cursor) = self.api.page(api::ORDERS, &query, cursor)?;
        let items = rows_of::<OrderDto>(rows)
            .iter()
            .filter_map(order_from)
            .filter(|order| filter.statuses.is_empty() || filter.statuses.contains(&order.status))
            .collect();
        Ok(Page { items, next_cursor })
    }

    /// The executions of the orders that changed in the window asked for, newest first.
    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let start = iso_time(
            filter
                .start_ms
                .unwrap_or_else(|| self.clock.now_ms() - FILLS_LOOKBACK_MS),
        );
        let limit = MAX_PAGE.to_string();
        let mut query = vec![
            ("account_number", self.account.as_str()),
            ("updated_at_start", &start),
            ("limit", &limit),
        ];
        if let Some(product) = &filter.product {
            query.push(("symbol", product.as_str()));
        }
        let (rows, next_cursor) = match &filter.order {
            Some(order) => {
                let path = format!("{}{}/", api::ORDERS, path_safe(order)?);
                let row = self.api.read(&path, &[("account_number", &self.account)])?;
                (vec![row], None)
            }
            None => self.api.page(api::ORDERS, &query, cursor)?,
        };
        let mut items: Vec<LiveFill> = rows_of::<OrderDto>(rows)
            .iter()
            .flat_map(fills_of)
            .filter(|fill| filter.start_ms.is_none_or(|from| fill.time_ms >= from))
            .filter(|fill| filter.end_ms.is_none_or(|to| fill.time_ms <= to))
            .collect();
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(Page { items, next_cursor })
    }

    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let start = iso_time(since_ms.saturating_sub(LOOKUP_SKEW_MS).max(0));
        // Every page is read: an order is only said to be missing once the whole list was.
        Ok(self
            .orders_where(&[("created_at_start", &start)])?
            .iter()
            .find(|row| row.client_order_id.as_deref() == Some(client_id.as_str()))
            .and_then(order_from))
    }
}

/// The executions of one order. Robinhood gives them no id, so one is made from what an execution
/// says, which stays the same however often it is read. The order's fee is shared among them by
/// size.
fn fills_of(order: &OrderDto) -> Vec<LiveFill> {
    let side = match order.side.as_str() {
        "buy" => Side::Buy,
        "sell" => Side::Sell,
        _ => return Vec::new(),
    };
    let executions: Vec<_> = order
        .executions
        .iter()
        .flatten()
        .filter_map(|e| {
            let time = e.timestamp.as_deref()?;
            Some((
                decimal(&e.effective_price)?,
                decimal(&e.quantity)?,
                time,
                time_ms(time)?,
            ))
        })
        .collect();
    let filled: Decimal = executions.iter().map(|(_, size, ..)| *size).sum();
    let fee = decimal(&order.fee_charged).unwrap_or(Decimal::ZERO);
    let mut seen: HashMap<String, u32> = HashMap::new();
    executions
        .into_iter()
        .map(|(price, size, time, time_ms)| {
            let key = format!("{}:{time}:{size}:{price}", order.id);
            let nth = seen.entry(key.clone()).or_default();
            *nth += 1;
            LiveFill {
                id: format!("{key}:{nth}"),
                order_id: OrderId::new(&order.id),
                product: ProductId::new(&order.symbol),
                side,
                price,
                size,
                fee: if filled > Decimal::ZERO {
                    (fee * size / filled)
                        .round_dp_with_strategy(8, RoundingStrategy::MidpointNearestEven)
                        .normalize()
                } else {
                    Decimal::ZERO
                },
                liquidity: None,
                time_ms,
            }
        })
        .collect()
}
