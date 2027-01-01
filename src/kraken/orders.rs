//! Order operations on a Kraken connection: preview, place, cancel, change, and reading orders and
//! trades.
//!
//! An order's id is Kraken's own transaction id (`OXXXXX-XXXXX-XXXXXX`), the same on REST and on the
//! stream. Orders and trades are listed for the whole account, so unlike a venue that lists per
//! market, nothing here needs to remember which markets were used.

use rust_decimal::Decimal;
use std::collections::BTreeMap;

use super::connection::{KrakenConnection, Rates, decode};
use super::mapping::{client_id_matches, fill_from, order_from, order_params, valid_client_id};
use super::wire::{
    AddOrderResult, CancelResult as CancelDto, ClosedOrdersResult, OpenOrdersResult, OrderDto,
    TradeDto, TradesHistoryResult,
};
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

/// The most trades in one page of the trade history, and how many a single trade lookup takes.
const MAX_TRADES_PAGE: u32 = 100;
const DEFAULT_PAGE: u32 = 50;
const TRADE_LOOKUP: usize = 20;
/// How far before an order's own time a lookup by client id starts, in seconds. A day: the time is by
/// this computer's clock, which may have been wrong or set since, and one that starts too late calls
/// an order that filled never placed. The list is of that one id, so it is no longer for it.
const LOOKBACK_SECONDS: i64 = 24 * 60 * 60;

fn as_fields<'a>(params: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
    params.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

/// What an order is expected to come to, from the prices at hand. All of it an estimate: Kraken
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
        (Some(rates), Some(takes), Some(quote)) => {
            quote.checked_mul(if takes { rates.taker } else { rates.maker })
        }
        _ => None,
    };
    // Whether a fee is added to a purchase or taken from a sale depends on the asset it is
    // charged in, which Kraken lets the account choose (see the order flags `fcib` and `fciq`).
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

/// A page cursor: Kraken's own token, and how many of that page's items were already handed out.
/// Kraken pages hold 50 orders whatever size was asked for.
fn split_cursor(cursor: Option<&str>) -> (Option<String>, usize) {
    let Some(cursor) = cursor.filter(|c| !c.is_empty()) else {
        return (None, 0);
    };
    match cursor.rsplit_once('~') {
        Some((token, skip)) => (
            Some(token.to_owned()).filter(|t| !t.is_empty()),
            skip.parse().unwrap_or(0),
        ),
        None => (Some(cursor.to_owned()), 0),
    }
}

fn join_cursor(token: &str, skip: usize) -> String {
    format!("{token}~{skip}")
}

fn page_size(asked: u32, default: u32, max: u32) -> u32 {
    if asked == 0 { default } else { asked }.clamp(1, max)
}

/// What Kraken says about a duplicate or malformed client id on an order means the earlier order
/// with this id may be live.
fn place_failure(error: BrokerError) -> BrokerError {
    let text = format!(
        "{} {}",
        error.code.as_deref().unwrap_or_default(),
        error.detail
    )
    .to_lowercase();
    let about_the_id = ["cl_ord_id", "duplicate", "already exist", "userref"]
        .iter()
        .any(|word| text.contains(word));
    if error.kind == ErrorKind::Rejected && about_the_id {
        return BrokerError {
            kind: ErrorKind::OutcomeUnknown,
            user_text: "Kraken says this order's id is already in use, very likely by this very order. It is being looked up."
                .to_owned(),
            ..error
        };
    }
    error
}

impl KrakenConnection {
    /// Asks Kraken to check the order without placing it (`validate=true` runs every check an order
    /// goes through and places nothing). The figures that come with it are estimated here from the
    /// best prices and the market's fee rates: Kraken does not preview them.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        let pair = self.pair_for(&draft.product)?;
        let params = order_params(draft, &pair, None, true)?;
        let mut problems = Vec::new();
        if let Err(error) = self.api.validate("AddOrder", &as_fields(&params)) {
            if error.kind != ErrorKind::Rejected {
                return Err(error);
            }
            problems.push(Problem {
                code: error.code.clone(),
                text: error.to_string(),
            });
        }
        // The prices help the estimate and are not what the preview is for: without them it still
        // says whether Kraken would take the order.
        let (bid, ask) = match crate::adapter::Connection::quote(self, &draft.product) {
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
            problems,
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
        // Nothing is sent under an id Kraken would not take: it could not be looked up either.
        if !valid_client_id(client_id.as_str()) {
            return Err(BrokerError::invalid(
                "This order's id is not one Kraken accepts. Nothing was sent.",
            ));
        }
        let pair = self.pair_for(&draft.product)?;
        let params = order_params(draft, &pair, Some(client_id.as_str()), false)?;
        let value = self
            .api
            .write("AddOrder", &as_fields(&params))
            .map_err(place_failure)?;
        // Kraken answered; from here a reply we cannot understand still means it may have acted.
        let response: AddOrderResult = serde_json::from_value(value).map_err(|_| {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Kraken's reply to the order could not be read. It may have been placed.",
            )
        })?;
        let Some(txid) = response.txid.into_iter().find(|id| !id.trim().is_empty()) else {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Kraken accepted the order but did not say which one. It must be looked up.",
            ));
        };
        Ok(PlacedOrder {
            order_id: OrderId::new(txid.trim()),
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
        if !plausible_order_id(id.as_str()) {
            return Ok(CancelOutcome::Rejected(
                "This is not an order that Kraken listed.".to_owned(),
            ));
        }
        let error = match self.api.write("CancelOrder", &[("txid", id.as_str())]) {
            Ok(value) => {
                let answer: CancelDto =
                    decode(value, "the answer to the cancel").unwrap_or(CancelDto {
                        count: -1,
                        pending: false,
                    });
                // `count` is how many orders were cancelled, and `pending` says the cancel waits on
                // the matching engine: both mean it was taken. A count of none is not a success.
                if answer.count > 0 || answer.pending {
                    return Ok(CancelOutcome::Requested);
                }
                if answer.count < 0 {
                    return Ok(CancelOutcome::Unknown(
                        "Kraken's answer to the cancel could not be read.".to_owned(),
                    ));
                }
                return Ok(self.why_not_open(
                    id,
                    &BrokerError::new(ErrorKind::Rejected, "Kraken cancelled nothing."),
                ));
            }
            Err(error) => error,
        };
        match error.kind {
            // "Unknown order": it is not open any more, or never was.
            ErrorKind::NotFound => Ok(self.why_not_open(id, &error)),
            ErrorKind::Rejected | ErrorKind::Invalid => {
                Ok(CancelOutcome::Rejected(error.to_string()))
            }
            ErrorKind::OutcomeUnknown => Ok(CancelOutcome::Unknown(error.to_string())),
            _ => Err(error),
        }
    }

    /// Kraken answers a cancel of an order that is no longer open with one error whatever became of
    /// it. Reading the order says whether it filled first.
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

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        if !plausible_order_id(id.as_str()) {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that Kraken listed.",
            ));
        }
        let value = self.api.read("QueryOrders", &[("txid", id.as_str())])?;
        let map: BTreeMap<String, OrderDto> = decode(value, "the order")?;
        let lookup = |raw: &str| self.product_named(raw);
        let found = map
            .get(id.as_str())
            .map(|dto| (id.as_str(), dto))
            .or_else(|| map.iter().next().map(|(txid, dto)| (txid.as_str(), dto)));
        let Some((txid, dto)) = found else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "Kraken has no such order.",
            ));
        };
        order_from(txid, dto, &lookup).ok_or_else(|| {
            BrokerError::new(
                ErrorKind::Invalid,
                "Kraken sent an order that could not be read.",
            )
        })
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let result: OpenOrdersResult = decode(self.api.read("OpenOrders", &[])?, "the order list")?;
        let lookup = |raw: &str| self.product_named(raw);
        Ok(result
            .open
            .iter()
            .filter_map(|(txid, dto)| order_from(txid, dto, &lookup))
            .collect())
    }

    /// The order placed under `client_id`: among the open orders, else among the closed ones.
    /// "No such order" is answered only when both lists were read and neither has it.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let lookup = |raw: &str| self.product_named(raw);
        let wanted = client_id.as_str();
        let open: OpenOrdersResult = decode(
            self.api.read("OpenOrders", &[("cl_ord_id", wanted)])?,
            "the order list",
        )?;
        let from_open = open
            .open
            .iter()
            .filter(|(_, dto)| client_id_matches(&dto.cl_ord_id, wanted))
            .find_map(|(txid, dto)| order_from(txid, dto, &lookup));
        if from_open.is_some() {
            return Ok(from_open);
        }
        let since = self.api.as_server_ms(since_ms);
        let start = (since.div_euclid(1000) - LOOKBACK_SECONDS)
            .max(0)
            .to_string();
        let closed: ClosedOrdersResult = decode(
            self.api.read(
                "ClosedOrders",
                &[
                    ("cl_ord_id", wanted),
                    ("start", start.as_str()),
                    ("closetime", "open"),
                ],
            )?,
            "the order list",
        )?;
        Ok(closed
            .closed
            .iter()
            .filter(|(_, dto)| client_id_matches(&dto.cl_ord_id, wanted))
            .find_map(|(txid, dto)| order_from(txid, dto, &lookup)))
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let (token, skip) = split_cursor(cursor);
        let limit = page_size(filter.limit, DEFAULT_PAGE, 500) as usize;
        let start = filter
            .start_ms
            .map(|ms| (ms.div_euclid(1000) - 1).max(0).to_string());
        let end = filter
            .end_ms
            .map(|ms| (ms.div_euclid(1000) + 1).to_string());
        let mut fields: Vec<(&str, &str)> = vec![("with_cursor", "true"), ("closetime", "close")];
        if let Some(token) = &token {
            fields.push(("cursor", token));
        }
        if let Some(start) = &start {
            fields.push(("start", start));
        }
        if let Some(end) = &end {
            fields.push(("end", end));
        }
        let page: ClosedOrdersResult =
            decode(self.api.read("ClosedOrders", &fields)?, "the order list")?;
        let lookup = |raw: &str| self.product_named(raw);
        // Kraken keys the page by id; a stable order makes "how many were handed out" mean the same
        // thing on the next request.
        let mut listed: Vec<LiveOrder> = page
            .closed
            .iter()
            .filter_map(|(txid, dto)| order_from(txid, dto, &lookup))
            .collect();
        listed.sort_by(|a, b| {
            b.updated_ms
                .cmp(&a.updated_ms)
                .then_with(|| b.id.as_str().cmp(a.id.as_str()))
        });
        let total = listed.len();
        let mut items = Vec::new();
        let mut consumed = skip.min(total);
        for order in listed.into_iter().skip(skip) {
            if items.len() >= limit {
                break;
            }
            consumed += 1;
            let wanted = (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                && filter.product.as_ref().is_none_or(|p| p == &order.product);
            if wanted {
                items.push(order);
            }
        }
        let next_token = page.cursor.map(|c| c.next).filter(|next| !next.is_empty());
        let next_cursor = if consumed < total {
            Some(join_cursor(token.as_deref().unwrap_or(""), consumed))
        } else {
            next_token.map(|next| join_cursor(&next, 0))
        };
        Ok(Page { items, next_cursor })
    }

    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let limit = page_size(filter.limit, DEFAULT_PAGE, MAX_TRADES_PAGE);
        let lookup = |raw: &str| self.product_named(raw);
        if let Some(order) = &filter.order {
            // One order's trades: its own list of trade ids, then those trades.
            if cursor.is_some_and(|c| !c.is_empty()) {
                return Ok(Page {
                    items: Vec::new(),
                    next_cursor: None,
                });
            }
            if !plausible_order_id(order.as_str()) {
                return Ok(Page {
                    items: Vec::new(),
                    next_cursor: None,
                });
            }
            let value = self.api.read(
                "QueryOrders",
                &[("txid", order.as_str()), ("trades", "true")],
            )?;
            let map: BTreeMap<String, OrderDto> = decode(value, "the order")?;
            let ids: Vec<&String> = map
                .values()
                .flat_map(|dto| dto.trades.iter())
                .filter(|id| !id.is_empty())
                .collect();
            let mut items: Vec<LiveFill> = Vec::new();
            for chunk in ids.chunks(TRADE_LOOKUP) {
                let list = chunk
                    .iter()
                    .map(|id| id.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let trades: BTreeMap<String, TradeDto> = decode(
                    self.api.read("QueryTrades", &[("txid", list.as_str())])?,
                    "the trade list",
                )?;
                items.extend(
                    trades
                        .iter()
                        .filter_map(|(txid, dto)| fill_from(txid, dto, &lookup)),
                );
            }
            items.retain(|fill| {
                filter.start_ms.is_none_or(|from| fill.time_ms >= from)
                    && filter.end_ms.is_none_or(|to| fill.time_ms <= to)
                    && filter.product.as_ref().is_none_or(|p| p == &fill.product)
            });
            items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
            items.truncate(limit as usize);
            return Ok(Page {
                items,
                next_cursor: None,
            });
        }

        let limit_text = limit.to_string();
        let pair = match &filter.product {
            Some(product) => Some(self.pair_for(product)?),
            None => None,
        };
        let start = filter
            .start_ms
            .map(|ms| (ms.div_euclid(1000) - 1).max(0).to_string());
        let end = filter
            .end_ms
            .map(|ms| (ms.div_euclid(1000) + 1).to_string());
        let mut fields: Vec<(&str, &str)> =
            vec![("with_cursor", "true"), ("limit", limit_text.as_str())];
        if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
            fields.push(("cursor", cursor));
        }
        if let Some(pair) = &pair {
            fields.push(("pair", pair));
        }
        if let Some(start) = &start {
            fields.push(("start", start));
        }
        if let Some(end) = &end {
            fields.push(("end", end));
        }
        let page: TradesHistoryResult =
            decode(self.api.read("TradesHistory", &fields)?, "the trade list")?;
        let mut items: Vec<LiveFill> = page
            .trades
            .iter()
            .filter_map(|(txid, dto)| fill_from(txid, dto, &lookup))
            .collect();
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        let next_cursor = page.cursor.map(|c| c.next).filter(|next| !next.is_empty());
        Ok(Page { items, next_cursor })
    }

    /// Why an order cannot be changed in place here, before anything is read or sent.
    fn check_editable(order: &LiveOrder, change: &OrderChange) -> Result<()> {
        if order.order_type != OrderType::Limit {
            return Err(BrokerError::unsupported(
                "Kraken orders are changed in place only when they are limit orders. Cancel this one and place a new one.",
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
        let spec = crate::adapter::Connection::product(self, &order.product)?;
        let problems = edit_issues(order, change, &spec)
            .into_iter()
            .map(|issue| issue_problem(&issue))
            .collect();
        let (bid, ask) = match crate::adapter::Connection::quote(self, &order.product) {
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
        if !plausible_order_id(order.id.as_str()) {
            return Err(BrokerError::invalid(
                "This is not an order that Kraken listed.",
            ));
        }
        let mut fields: Vec<(&str, String)> = vec![("txid", order.id.as_str().to_owned())];
        let current_size = match order.size {
            Some(OrderSize::Base(size)) => Some(size),
            _ => None,
        };
        // Only what differs is sent: `order_qty` is the new *total* quantity, `limit_price` the
        // new price.
        if let Some(size) = change.size.filter(|size| Some(*size) != current_size) {
            fields.push(("order_qty", size.to_string()));
        }
        if let Some(price) = change
            .price
            .filter(|price| Some(*price) != order.limit_price)
        {
            fields.push(("limit_price", price.to_string()));
        }
        if fields.len() == 1 {
            return Err(BrokerError::invalid("That is how the order already is."));
        }
        if order.post_only {
            // A post-only order must stay post-only: Kraken refuses a price that would cross.
            fields.push(("post_only", "true".to_owned()));
        }
        let sent: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.api.write("AmendOrder", &sent)?;
        Ok(EditOutcome::Native)
    }
}

/// Kraken's order ids are letters, digits and dashes (`OAAAAA-BBBBB-CCCCCC`).
fn plausible_order_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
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
        // Kraken would cancel what is left of the order instead of changing it.
        EditIssue::SizeBelowFilled => Problem {
            code: Some("SIZE_BELOW_FILLED".to_owned()),
            text: "The size cannot be less than what has already filled; Kraken would cancel the rest of the order instead.".to_owned(),
        },
    }
}

#[cfg(test)]
mod estimate_tests {
    use super::*;
    use crate::model::types::{ProductId, StopDirection};

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn rates() -> Rates {
        Rates {
            maker: d("0.0025"),
            taker: d("0.004"),
        }
    }

    fn limit(side: Side, price: &str, tif: TimeInForce, post_only: bool) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTC/USD"),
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
        assert_eq!(resting.fees, Some(d("0.5")));
        assert_eq!(resting.total, Some(d("200.5")));
        let crossing = estimate(
            &limit(Side::Buy, "102", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(crossing.fees, Some(d("0.816")), "taker on 204");
        let selling = estimate(
            &limit(Side::Sell, "100", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(
            selling.total,
            Some(d("199.5")),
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
        assert_eq!(post.fees, Some(d("1")));
        let ioc = estimate(
            &limit(Side::Buy, "100", TimeInForce::ImmediateOrCancel, false),
            None,
            None,
            Some(&rates()),
        );
        assert_eq!(ioc.fees, Some(d("0.8")));
    }

    #[test]
    fn nothing_is_guessed_when_a_figure_cannot_be_known() {
        let unknown = estimate(
            &limit(Side::Buy, "100", TimeInForce::GoodTilCancelled, false),
            None,
            None,
            Some(&rates()),
        );
        assert_eq!(unknown.quote, Some(d("200")));
        assert_eq!(unknown.fees, None);
        assert_eq!(unknown.total, None);
        let no_rates = estimate(
            &limit(Side::Buy, "100", TimeInForce::ImmediateOrCancel, false),
            None,
            None,
            None,
        );
        assert_eq!(no_rates.fees, None);
        let market = OrderDraft {
            product: ProductId::new("BTC/USD"),
            side: Side::Buy,
            kind: OrderKind::Market {
                size: OrderSize::Base(d("1")),
            },
            approved: Default::default(),
            reduce_only: false,
        };
        let none = estimate(&market, None, None, Some(&rates()));
        assert_eq!(none.quote, None);
        assert_eq!(none.base, Some(d("1")));
    }

    #[test]
    fn a_stop_is_priced_at_its_limit_and_assumed_to_take() {
        let stop = OrderDraft {
            product: ProductId::new("BTC/USD"),
            side: Side::Sell,
            kind: OrderKind::StopLimit {
                base_size: d("1"),
                stop_price: d("95"),
                limit_price: d("94"),
                direction: StopDirection::Down,
                tif: TimeInForce::GoodTilCancelled,
            },
            approved: Default::default(),
            reduce_only: false,
        };
        let figures = estimate(&stop, None, None, Some(&rates()));
        assert_eq!(figures.quote, Some(d("94")));
        assert_eq!(figures.fees, Some(d("0.376")));
    }

    #[test]
    fn a_reply_that_may_mean_the_order_was_placed_is_not_a_refusal() {
        let duplicate = place_failure(
            BrokerError::new(ErrorKind::Rejected, "Kraken refused the order: x.")
                .with_code("EOrder:Duplicate cl_ord_id"),
        );
        assert_eq!(duplicate.kind, ErrorKind::OutcomeUnknown);
        let funds = place_failure(
            BrokerError::new(
                ErrorKind::Rejected,
                "Kraken refused the order: Insufficient funds.",
            )
            .with_code("EOrder:Insufficient funds"),
        );
        assert_eq!(funds.kind, ErrorKind::Rejected, "a clear refusal stays one");
    }

    #[test]
    fn a_cursor_remembers_how_much_of_a_page_was_handed_out() {
        assert_eq!(split_cursor(None), (None, 0));
        assert_eq!(split_cursor(Some("")), (None, 0));
        assert_eq!(split_cursor(Some("abc~7")), (Some("abc".to_owned()), 7));
        assert_eq!(split_cursor(Some("~3")), (None, 3));
        assert_eq!(split_cursor(Some("abc")), (Some("abc".to_owned()), 0));
        assert_eq!(
            split_cursor(Some(&join_cursor("a~b", 2))),
            (Some("a~b".to_owned()), 2)
        );
    }

    #[test]
    fn only_plausible_order_ids_are_sent() {
        assert!(plausible_order_id("OABCDE-FGHIJ-KLMNOP"));
        for bad in ["", "a b", "x&nonce=1", &"A".repeat(60), "O1,O2"] {
            assert!(!plausible_order_id(bad), "{bad:?}");
        }
    }
}
