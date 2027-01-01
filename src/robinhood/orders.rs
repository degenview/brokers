//! Order operations on a Robinhood connection: preview, place, cancel, and reading orders and
//! fills.
//!
//! Robinhood has no preview and no list of fills: a preview is worked out from its estimated
//! price, and fills are the executions inside each order.

use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::api::{self, Tier};
use super::connection::{RobinhoodConnection, lock, rows_of, unreadable};
use super::mapping::{is_sell_only, order_body, order_from};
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
/// Besides asking for every working state by name, orders changed this lately are read, so one
/// whose state no filter answers is still found.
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
const TAX_NOTE: &str = "Robinhood withholds tax from sales on this account, and refuses them \
                        until your tax status is confirmed at robinhood.com/tax-certification.";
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
        let fee_tiers = self.tier == Tier::Fee;
        if let Err(error) = order_body(draft, &ClientOrderId::new("preview"), fee_tiers) {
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
        // Robinhood's own fee and total are for a trade at its price now: a market order.
        let at_market = matches!(draft.kind, OrderKind::Market { .. });
        let stated = |amount: &Value| decimal(amount).filter(|_| at_market);
        let fee = match self.tier {
            Tier::Fee => stated(&row.est_fee)
                .or_else(|| decimal(&row.fee_ratio).map(|ratio| (value * ratio).round_dp(2))),
            Tier::Spread => None,
        };
        let total = match draft.side {
            Side::Buy => {
                stated(&row.est_total_cost).unwrap_or_else(|| value + fee.unwrap_or(Decimal::ZERO))
            }
            Side::Sell => stated(&row.est_total_credit)
                .unwrap_or_else(|| value - fee.unwrap_or(Decimal::ZERO)),
        };

        let account = self.current_account()?;
        let mut problems = Vec::new();
        // Robinhood's smallest order is stated in money on the fee-tier list, and the size a
        // person types is in the asset.
        if spec.quote_min > Decimal::ZERO && value < spec.quote_min {
            problems.push(problem(format!(
                "Robinhood takes orders of at least {} {}.",
                spec.quote_min.normalize(),
                spec.quote
            )));
        }
        if draft.side == Side::Buy && is_sell_only(&account.status) {
            problems.push(problem(
                "This Robinhood account only accepts sales right now.",
            ));
        }
        if draft.side == Side::Buy && lock(&self.sell_only).contains(draft.product.as_str()) {
            problems.push(problem("This market only accepts sales right now."));
        }
        let balances = self.balances_of(&account)?;
        let short = match draft.side {
            // A buy has to cover the fee as well.
            Side::Buy => {
                let available: Decimal = balances
                    .iter()
                    .filter(|balance| balance.asset == spec.quote)
                    .map(|balance| balance.available)
                    .sum();
                (available < total).then(|| (spec.quote.clone(), total, available))
            }
            Side::Sell => funds_shortfall(&spec, draft, &balances, Some(market))
                .map(|short| (short.asset, short.needed, short.available)),
        };
        if let Some((asset, needed, available)) = short {
            problems.push(problem(format!(
                "Not enough {asset}: {} needed, {} available.",
                needed.normalize(),
                available.normalize()
            )));
        }
        let quote = self.quote(&draft.product)?;
        let mut warnings = vec![ESTIMATE_NOTE.to_owned()];
        if self.tier == Tier::Spread {
            warnings.push(SPREAD_NOTE.to_owned());
        }
        if draft.side == Side::Sell && account.is_subject_to_tax_withholding == Some(true) {
            warnings.push(TAX_NOTE.to_owned());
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
        let body = order_body(draft, client_id, self.tier == Tier::Fee)?;
        let answer = self
            .api
            .place(&self.tier.place(&self.account), &body)
            .map_err(|mut error| {
                if self.tier == Tier::Fee && error.kind == ErrorKind::Permission {
                    error.user_text = "Robinhood did not let this key place an order with fee \
                        tiers. Enable that action for the key, or connect again choosing orders \
                        without fee tiers."
                        .to_owned();
                }
                error
            })?;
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
        // Version 2's state filter cannot name a partly filled order; version 1's can, and its list
        // is of every account, so each row says which. Its rows state no fee, so one never replaces
        // a row of version 2.
        let mut open = BTreeMap::new();
        let mut keep = |order: LiveOrder| open.insert(order.id.as_str().to_owned(), order);
        let mut listed = self.orders_where(&[("state", "open")])?;
        listed.extend(self.orders_where(&[("state", "pending")])?);
        let known: BTreeSet<String> = listed.iter().map(|row| row.id.clone()).collect();
        listed.iter().filter_map(order_from).for_each(|order| {
            keep(order);
        });
        let partial: Vec<OrderDto> = rows_of(
            self.api
                .list(api::ORDERS_V1, &[("state", "partially_filled")])?,
        );
        for row in partial {
            if known.contains(&row.id) || !self.is_ours(row.account_number.as_deref()) {
                continue;
            }
            // Version 1's row states no fee, so the order itself is asked of version 2.
            if let Some(order) = self
                .do_order(&OrderId::new(&row.id))
                .ok()
                .or_else(|| order_from(&row))
            {
                keep(order);
            }
        }
        // The last read wins, so one that finished between two reads is not left open.
        for order in self
            .orders_where(&[("updated_at_start", &recent)])?
            .iter()
            .filter_map(order_from)
        {
            keep(order);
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
            // The window is read whole: a list of orders says nothing about when each filled, so
            // the newest fill can be on any page of it.
            None => {
                let mut rows = Vec::new();
                let mut next = cursor.map(str::to_owned);
                for _ in 0..api::MAX_PAGES {
                    let (page, after) = self.api.page(api::ORDERS, &query, next.as_deref())?;
                    rows.extend(page);
                    next = after;
                    if next.is_none() {
                        break;
                    }
                }
                (rows, next)
            }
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
        // Every page is read: an order is only said to be missing once the whole list was, and
        // each of its rows was seen to be another order. "Missing" clears the record of an order.
        let rows = self.api.list(
            api::ORDERS,
            &[
                ("account_number", &self.account),
                ("created_at_start", &start),
            ],
        )?;
        if let Some(order) = find_in(rows, client_id)? {
            return Ok(Some(order));
        }
        // An order placed without fee tiers went through version 1, whose list is of every
        // account: it is read too before an order is called missing.
        let mut rows = self
            .api
            .list(api::ORDERS_V1, &[("created_at_start", &start)])?;
        rows.retain(|row| self.is_ours(row.get("account_number").and_then(Value::as_str)));
        find_in(rows, client_id)
    }

    /// Whether a row of version 1's list, which names its account, is of this one.
    fn is_ours(&self, account: Option<&str>) -> bool {
        account.is_none_or(|account| account == self.account)
    }
}

/// The order with `client_id` among `rows`, or `None` when every row was seen to be another.
fn find_in(rows: Vec<Value>, client_id: &ClientOrderId) -> Result<Option<LiveOrder>> {
    let mut unsure = false;
    for row in rows {
        let listed = row.get("client_order_id").and_then(Value::as_str);
        let ours = listed == Some(client_id.as_str());
        if listed.is_some() && !ours {
            continue;
        }
        let order = serde_json::from_value::<OrderDto>(row).ok();
        match (ours, order) {
            (true, order) => {
                return order
                    .as_ref()
                    .and_then(order_from)
                    .map(Some)
                    .ok_or_else(|| unreadable("an order"));
            }
            // Read whole, and it carries no client id: not one of ours.
            (false, Some(_)) => {}
            (false, None) => unsure = true,
        }
    }
    if unsure {
        return Err(unreadable("a list of orders"));
    }
    Ok(None)
}

/// The executions of one order. Robinhood gives them no id, so one is made from what an execution
/// says, which stays the same however often it is read. The order's fee is shared among them by
/// what each was worth, as a fee rate would have it.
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
    let filled: Decimal = executions
        .iter()
        .map(|(price, size, ..)| price * size)
        .sum();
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
                    (fee * price * size / filled)
                        .round_dp_with_strategy(8, RoundingStrategy::MidpointNearestEven)
                        .normalize()
                } else {
                    Decimal::ZERO
                },
                liquidity: None,
                time_ms,
                cause: Default::default(),
            }
        })
        .collect()
}
