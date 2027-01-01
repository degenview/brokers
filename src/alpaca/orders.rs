//! Order operations on an Alpaca connection: preview, place, cancel, change, and reading orders
//! and fills.
//!
//! An order's id here is Alpaca's own UUID. Lists name no market unless asked to, so nothing here
//! needs to remember which markets were used.

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::api::order_is_absent;
use super::connection::{AlpacaConnection, object_of, page_of};
use super::mapping::{self, client_id_ok, fill_from, order_body, order_from};
use super::wire::{ClockDto, FillDto, OrderDto, format_time_ms, opt_decimal};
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

/// The most Alpaca lists in one answer of orders.
const MAX_ORDER_PAGE: u32 = 500;
const DEFAULT_PAGE: u32 = 50;
/// The most Alpaca lists in one answer of fills (`page_size`).
const MAX_FILL_PAGE: u32 = 100;
/// How many pages of open orders are read before a list is called too long.
const MAX_OPEN_PAGES: usize = 5;

/// What an order is expected to come to, from the prices at hand. All of it an estimate: Alpaca
/// states none of it before the order is placed.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Estimate {
    pub base: Option<Decimal>,
    pub quote: Option<Decimal>,
    pub price: Option<Decimal>,
}

pub(super) fn estimate(draft: &OrderDraft, bid: Option<Decimal>, ask: Option<Decimal>) -> Estimate {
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
    Estimate { base, quote, price }
}

fn page_size(asked: u32, max: u32) -> u32 {
    if asked == 0 { DEFAULT_PAGE } else { asked }.clamp(1, max)
}

/// A page cursor of the order lists: the id of the last order read.
const ORDER_CURSOR: &str = "o:";

fn order_cursor(cursor: Option<&str>) -> Option<&str> {
    cursor
        .and_then(|c| c.strip_prefix(ORDER_CURSOR))
        .filter(|id| mapping::is_order_id(id))
}

impl AlpacaConnection {
    /// Alpaca cannot check an order without placing it, so a preview is the figures worked out
    /// here from the best prices, checked against what the account holds. The market's own rules
    /// are checked before (the model validates a draft against them) and by Alpaca when the order
    /// is sent.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        let mut preview = OrderPreview::default();
        // An order that cannot be made at all (a stop on the wrong side of the market, a part of
        // a share that lasts until cancelled) is said so now, next to the figures.
        if let Err(error) = order_body(draft, "preview") {
            preview.problems.push(Problem {
                code: None,
                text: error.to_string(),
            });
        }
        if let Some(reason) = self.block_reason() {
            preview.problems.push(Problem {
                code: Some("ACCOUNT_BLOCKED".to_owned()),
                text: reason,
            });
        }
        let (bid, ask) = match Connection::quote(self, &draft.product) {
            Ok(quote) => (quote.bid, quote.ask),
            Err(_) => (None, None),
        };
        let figures = estimate(draft, bid, ask);
        preview.order_total = figures.quote;
        preview.fees = Some(Decimal::ZERO);
        preview.base_size = figures.base;
        preview.quote_size = figures.quote;
        preview.best_bid = bid;
        preview.best_ask = ask;
        preview.estimated_average_price = figures.price;

        // What the account can pay for, or has to sell.
        match draft.side {
            Side::Buy => {
                if let (Some(total), Ok(account)) = (figures.quote, self.account())
                    && let Some(power) = opt_decimal(&account.buying_power)
                    && power < total
                {
                    preview.problems.push(Problem {
                        code: Some("INSUFFICIENT_BUYING_POWER".to_owned()),
                        text: format!(
                            "{} says this account's buying power is {} USD, less than this order's estimated cost of {} USD.",
                            self.env.label,
                            power.normalize(),
                            total.round_dp(2).normalize()
                        ),
                    });
                }
            }
            Side::Sell => {
                if let (Some(size), Ok(available)) =
                    (draft.base_size(), self.sellable(&draft.product))
                    && size > available
                {
                    preview.problems.push(Problem {
                        code: Some("INSUFFICIENT_SHARES".to_owned()),
                        text: format!(
                            "This account has {} {} available to sell, fewer than this order's {}. Selling short is not available here.",
                            available.normalize(),
                            draft.product,
                            size.normalize()
                        ),
                    });
                }
            }
        }
        if matches!(draft.kind, OrderKind::Market { .. }) && figures.price.is_some() {
            preview.warnings.push(
                "A market order fills at the price the market has when it reaches it. The figures here use Alpaca's latest free (IEX) price."
                    .to_owned(),
            );
        }
        if draft.side == Side::Sell {
            preview.warnings.push(
                "Alpaca charges no commission. Small regulatory fees on a sale are billed to the account later and are not in these figures."
                    .to_owned(),
            );
        }
        // A closed market takes the order and holds it for the next session.
        if let Ok(value) = self.api.read("/v2/clock", &[])
            && let Some(clock) = object_of::<ClockDto>(value)
            && !clock.is_open
        {
            preview.warnings.push(
                "The US market is closed now. A day order placed now waits for the next regular session."
                    .to_owned(),
            );
        }
        Ok(preview)
    }

    /// The shares of `product` the account holds long and has not committed to other orders: what
    /// a sale can close.
    fn sellable(&self, product: &crate::model::types::ProductId) -> Result<Decimal> {
        Ok(self
            .positions()?
            .iter()
            .filter(|p| p.symbol.eq_ignore_ascii_case(product.as_str()))
            .filter(|p| p.side.is_empty() || p.side == "long")
            .filter_map(|p| opt_decimal(&p.qty_available).or_else(|| opt_decimal(&p.qty)))
            .sum::<Decimal>())
    }

    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        // Nothing is sent when the account cannot trade, or under an id that could not be looked
        // up again.
        if let Some(reason) = self.block_reason() {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                format!("{reason} Nothing was sent."),
            ));
        }
        if !client_id_ok(client_id.as_str()) {
            return Err(BrokerError::invalid(
                "This order's id is not one Alpaca accepts. Nothing was sent.",
            ));
        }
        let body = order_body(draft, client_id.as_str())?;
        // Only a stock or ETF that Alpaca lists is traded here. The runtime checks the market
        // before it asks, but this is the one door every order goes through: a caller that skips
        // the runtime (a crypto pair, a ticker Alpaca does not list as a stock) is refused too.
        self.require_listed_stock(&draft.product)?;
        let answer = self.api.place("/v2/orders", &body)?;
        // Alpaca answered "accepted"; from here a reply without the order's id still means it may
        // have acted.
        let unconfirmed = || {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Alpaca accepted the order but did not say which one. It must be looked up.",
            )
        };
        let dto: OrderDto = object_of(answer).ok_or_else(unconfirmed)?;
        if !mapping::is_order_id(&dto.id) {
            return Err(unconfirmed());
        }
        Ok(PlacedOrder {
            order_id: OrderId::new(dto.id),
            product: draft.product.clone(),
            side: draft.side,
        })
    }

    /// Refuses a ticker that Alpaca does not list as a stock or ETF. A ticker read as one stays
    /// read for this connection, so an order does not wait for the same answer twice.
    fn require_listed_stock(&self, product: &crate::model::types::ProductId) -> Result<()> {
        if self
            .listed
            .lock()
            .is_ok_and(|set| set.contains(product.as_str()))
        {
            return Ok(());
        }
        Connection::product(self, product)?;
        if let Ok(mut set) = self.listed.lock() {
            set.insert(product.as_str().to_owned());
        }
        Ok(())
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
        let Some(path) = Self::order_path(id) else {
            return Ok(CancelOutcome::Rejected(format!(
                "This is not an order that {} listed.",
                self.env.label
            )));
        };
        match self.api.cancel(&path) {
            // Accepted (204) is not cancelled: the order's own state says when it is.
            Ok(_) => Ok(CancelOutcome::Requested),
            // "Filled, cancelled or not there": reading the order says which.
            Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::Rejected) => {
                Ok(self.why_not_open(id, &error))
            }
            Err(error) => match error.kind {
                ErrorKind::Invalid => Ok(CancelOutcome::Rejected(error.to_string())),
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
                // A change is being applied: the order will be replaced by another.
                OrderStatus::EditQueued => CancelOutcome::BeingReplaced,
                _ => CancelOutcome::Rejected(refusal.to_string()),
            },
            Err(error) if order_is_absent(&error) => CancelOutcome::NotFound,
            Err(_) => CancelOutcome::Rejected(refusal.to_string()),
        }
    }

    /// The order that replaced `order`, as Alpaca names it on the old one.
    pub(super) fn do_replacement_of(&self, order: &LiveOrder) -> Result<Option<OrderId>> {
        let Some(path) = Self::order_path(&order.id) else {
            return Ok(None);
        };
        let value = self.api.read(&path, &[("nested", "false")])?;
        Ok(object_of::<OrderDto>(value)
            .and_then(|dto| dto.replaced_by)
            .filter(|id| mapping::is_order_id(id))
            .map(OrderId::new))
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let Some(path) = Self::order_path(id) else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                format!("This is not an order that {} listed.", self.env.label),
            ));
        };
        let value = self.api.read(&path, &[("nested", "false")])?;
        object_of::<OrderDto>(value)
            .as_ref()
            .and_then(order_from)
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::NotFound,
                    format!("{} has no such order.", self.env.label),
                )
            })
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let limit = MAX_ORDER_PAGE.to_string();
        let mut orders: Vec<LiveOrder> = Vec::new();
        let mut before: Option<String> = None;
        for _ in 0..MAX_OPEN_PAGES {
            let mut query = vec![
                ("status", "open"),
                ("limit", limit.as_str()),
                ("direction", "desc"),
                ("nested", "false"),
            ];
            if let Some(last) = &before {
                query.push(("before_order_id", last));
            }
            // A page is as long as Alpaca sent it, not as many rows as could be read: one odd
            // row must not end the list early.
            let page = page_of::<OrderDto>(self.api.read("/v2/orders", &query)?, "id");
            let count = page.sent;
            let before_next = page.last_key;
            for order in page.rows.iter().filter_map(order_from) {
                if !orders.iter().any(|o| o.id == order.id) {
                    orders.push(order);
                }
            }
            if count < MAX_ORDER_PAGE as usize {
                return Ok(orders);
            }
            // A full page that cannot be followed (no readable last id, or the same one again)
            // would hide the rest: that is an error, never a shorter list.
            let next = before_next
                .filter(|id| mapping::is_order_id(id))
                .filter(|id| before.as_deref() != Some(id.as_str()));
            before = next;
            if before.is_none() {
                return Err(self.unfollowable("open orders"));
            }
        }
        // Better no list than one that quietly leaves orders out.
        Err(BrokerError::new(
            ErrorKind::Transient,
            format!(
                "{} has more open orders than can be read at once.",
                self.env.label
            ),
        ))
    }

    /// The order placed under `client_id`, asked of Alpaca directly. "No such order" is answered
    /// only by Alpaca's own code: a 404 without it (a gateway, a proxy) leaves the order
    /// unconfirmed.
    pub(super) fn do_find(&self, client_id: &ClientOrderId) -> Result<Option<LiveOrder>> {
        if !client_id_ok(client_id.as_str()) {
            return Ok(None);
        }
        match self.api.read(
            "/v2/orders:by_client_order_id",
            &[("client_order_id", client_id.as_str())],
        ) {
            // Only Alpaca's own "not found" says the order is absent. An answer that is not this
            // order (unreadable, or another client id) proves nothing: the order stays unconfirmed.
            Ok(value) => object_of::<OrderDto>(value)
                .as_ref()
                .filter(|dto| dto.client_order_id.as_deref() == Some(client_id.as_str()))
                .and_then(order_from)
                .map(Some)
                .ok_or_else(|| {
                    BrokerError::new(
                        ErrorKind::Transient,
                        format!(
                            "{} answered, but not with this order. It is not treated as missing.",
                            self.env.label
                        ),
                    )
                }),
            Err(error) if order_is_absent(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A full page of `what` whose last row names no id to continue from.
    fn unfollowable(&self, what: &str) -> BrokerError {
        BrokerError::new(
            ErrorKind::Transient,
            format!(
                "{} sent a full page of {what} that cannot be followed to the next.",
                self.env.label
            ),
        )
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let limit = page_size(filter.limit, MAX_ORDER_PAGE);
        let limit_text = limit.to_string();
        // Only finished orders are asked for when only finished ones are wanted.
        let only_finished = !filter.statuses.is_empty()
            && filter.statuses.iter().all(|status| status.is_terminal());
        let mut query: Vec<(&str, &str)> = vec![
            ("status", if only_finished { "closed" } else { "all" }),
            ("limit", limit_text.as_str()),
            ("direction", "desc"),
            ("nested", "false"),
        ];
        if let Some(product) = &filter.product {
            query.push(("symbols", product.as_str()));
        }
        // A time window goes with the first page; the next ones are asked for by the order they
        // follow, which Alpaca does not allow to be combined with a time.
        let after = filter.start_ms.map(|ms| format_time_ms(ms.max(0)));
        let until = filter.end_ms.map(|ms| format_time_ms(ms.max(0)));
        let continuing = order_cursor(cursor);
        if let Some(last) = continuing {
            query.push(("before_order_id", last));
        } else {
            if let Some(after) = &after {
                query.push(("after", after));
            }
            if let Some(until) = &until {
                query.push(("until", until));
            }
        }
        // The page is as long as Alpaca sent it, and the next one starts after the last row it
        // sent, whether or not that row could be read: one odd row must not end the history.
        let raw = page_of::<OrderDto>(self.api.read("/v2/orders", &query)?, "id");
        let count = raw.sent;
        let page = raw.rows;
        let items: Vec<LiveOrder> = page
            .iter()
            .filter_map(order_from)
            .filter(|order| {
                (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                    && filter.product.as_ref().is_none_or(|p| p == &order.product)
                    && filter
                        .start_ms
                        .is_none_or(|start| order.created_ms.is_none_or(|t| t >= start))
                    && filter
                        .end_ms
                        .is_none_or(|end| order.created_ms.is_none_or(|t| t < end))
            })
            .collect();
        // The listing is newest first: once it reaches back past the start, nothing older is wanted.
        let past_start = filter.start_ms.is_some_and(|start| {
            page.iter()
                .filter_map(order_from)
                .filter_map(|order| order.created_ms)
                .min()
                .is_some_and(|oldest| oldest < start)
        });
        let next_cursor = if count >= limit as usize && !past_start {
            // A full page that cannot be followed would hide the rest: an error, never a shorter
            // history.
            let last = raw
                .last_key
                .filter(|id| mapping::is_order_id(id))
                .ok_or_else(|| self.unfollowable("orders"))?;
            Some(format!("{ORDER_CURSOR}{last}"))
        } else {
            None
        };
        Ok(Page { items, next_cursor })
    }

    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let limit = page_size(filter.limit, MAX_FILL_PAGE);
        let limit_text = limit.to_string();
        let mut query: Vec<(&str, &str)> =
            vec![("page_size", limit_text.as_str()), ("direction", "desc")];
        if let Some(order) = &filter.order {
            if !mapping::is_order_id(order.as_str()) {
                // Not an order Alpaca listed: it has no fills.
                return Ok(Page {
                    items: Vec::new(),
                    next_cursor: None,
                });
            }
            query.push(("order_id", order.as_str()));
        }
        let after = filter.start_ms.map(|ms| format_time_ms(ms.max(0)));
        let until = filter.end_ms.map(|ms| format_time_ms(ms.max(0)));
        if let Some(after) = &after {
            query.push(("after", after));
        }
        if let Some(until) = &until {
            query.push(("until", until));
        }
        if let Some(token) = cursor.filter(|token| !token.is_empty()) {
            query.push(("page_token", token));
        }
        let raw = page_of::<FillDto>(self.api.read("/v2/account/activities/FILL", &query)?, "id");
        let page = raw.rows;
        // As for orders: the page is as long as Alpaca sent it, and the next starts after the
        // last row it sent.
        let next_cursor = if raw.sent >= limit as usize {
            Some(
                raw.last_key
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| self.unfollowable("fills"))?,
            )
        } else {
            None
        };
        let mut items: Vec<LiveFill> = page
            .iter()
            .filter_map(fill_from)
            .filter(|fill| filter.product.as_ref().is_none_or(|p| p == &fill.product))
            .collect();
        // Newest first by when the trade happened.
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(Page { items, next_cursor })
    }

    /// Why an order cannot be changed here, before anything is read or sent.
    fn check_editable(order: &LiveOrder, change: &OrderChange) -> Result<()> {
        if !matches!(order.order_type, OrderType::Limit | OrderType::StopLimit) {
            return Err(BrokerError::unsupported(
                "Alpaca orders are changed only when they are limit or stop-limit orders. Cancel this one and place a new one.",
            ));
        }
        if order.status != OrderStatus::Open {
            return Err(BrokerError::unsupported(
                "Alpaca cannot change an order that has not reached the market yet, or is being changed or cancelled. Wait for it to settle.",
            ));
        }
        let Some(OrderSize::Base(size)) = order.size else {
            return Err(BrokerError::unsupported(
                "This order is sized in dollars, which Alpaca does not change. Cancel it and place a new one.",
            ));
        };
        // "You can only patch full shares for now": a part of a share is never changed.
        let new_size = change.size.unwrap_or(size);
        if size != size.trunc() || new_size != new_size.trunc() {
            return Err(BrokerError::unsupported(
                "Alpaca changes only orders for whole shares. Cancel this one and place a new one.",
            ));
        }
        if change.stop_price.is_some() && order.order_type != OrderType::StopLimit {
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
        let mut problems: Vec<_> = edit_issues(order, change, &spec)
            .into_iter()
            .map(|issue| issue_problem(&issue))
            .collect();
        if let Err(error) = self.require_closing_sale(order)
            && error.kind == ErrorKind::Invalid
        {
            problems.push(Problem {
                code: Some("OPENS_POSITION".to_owned()),
                text: error.to_string(),
            });
        }
        if let Some(new_size) = change.size
            && let Err(error) = self.check_added_shares(order, new_size)
            && error.kind == ErrorKind::Invalid
        {
            problems.push(Problem {
                code: Some("INSUFFICIENT_SHARES".to_owned()),
                text: error.to_string(),
            });
        }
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
            (Some(price), Some(size)) => estimate(
                &OrderDraft {
                    product: order.product.clone(),
                    side: order.side,
                    kind: OrderKind::Limit {
                        base_size: size,
                        price,
                        tif: order.tif.unwrap_or(TimeInForce::GoodTilCancelled),
                        post_only: false,
                    },
                    approved: Default::default(),
                    reduce_only: false,
                },
                bid,
                ask,
            ),
            _ => Estimate::default(),
        };
        Ok(EditPreview {
            order_total: figures.quote,
            fees: Some(Decimal::ZERO),
            base_size: figures.base,
            quote_size: figures.quote,
            best_bid: bid,
            best_ask: ask,
            problems,
            // The runtime stamps the order the preview was worked out for.
            base: None,
        })
    }

    /// Refuses a change to a sale that Alpaca does not say closes a position.
    ///
    /// A change replaces the order but keeps what it does to the position. An order placed
    /// elsewhere, or by a client that did not say so, may be `sell_to_open`: a change that lets
    /// it fill would open a short, which this interface does not offer, and it would not need
    /// more shares to do it, so the check on added shares alone does not catch it. Alpaca's own
    /// word is read now, not remembered: only `sell_to_close` is known to be closing.
    fn require_closing_sale(&self, order: &LiveOrder) -> Result<()> {
        if order.side != Side::Sell {
            return Ok(());
        }
        let Some(path) = Self::order_path(&order.id) else {
            return Ok(());
        };
        let value = self.api.read(&path, &[("nested", "false")])?;
        let intent = object_of::<OrderDto>(value).and_then(|dto| dto.position_intent);
        if intent.as_deref() == Some("sell_to_close") {
            return Ok(());
        }
        Err(BrokerError::invalid(format!(
            "{} does not say that this sale closes a position (it says {}). Changing it could open a short, which is not available here. Cancel it and place a new sale. Nothing was sent.",
            self.env.label,
            intent.as_deref().unwrap_or("nothing")
        )))
    }

    /// Refuses a sale made larger than the account's free shares can cover.
    fn check_added_shares(&self, order: &LiveOrder, new_size: Decimal) -> Result<()> {
        let Some(OrderSize::Base(current)) = order.size else {
            return Ok(());
        };
        if order.side != Side::Sell || new_size <= current {
            return Ok(());
        }
        let free = self.sellable(&order.product)?;
        if new_size - current > free {
            return Err(BrokerError::invalid(format!(
                "This account has {} {} not committed to other orders, fewer than the {} this change adds. Selling short is not available here. Nothing was sent.",
                free.normalize(),
                order.product,
                (new_size - current).normalize()
            )));
        }
        Ok(())
    }

    pub(super) fn do_amend(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditOutcome> {
        Self::check_editable(order, change)?;
        if let Some(reason) = self.block_reason() {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                format!("{reason} Nothing was sent."),
            ));
        }
        let Some(path) = Self::order_path(&order.id) else {
            return Err(BrokerError::invalid(format!(
                "This is not an order that {} listed.",
                self.env.label
            )));
        };
        let Some(OrderSize::Base(current_size)) = order.size else {
            return Err(BrokerError::invalid("This order has no size to change."));
        };
        let size = change.size.unwrap_or(current_size);
        // A sale must still close a position: it is one Alpaca says closes, and a larger one has
        // free shares for the extra, or it would open a short.
        self.require_closing_sale(order)?;
        self.check_added_shares(order, size)?;
        let price = change.price.or(order.limit_price);
        let stop = change.stop_price.or(order.stop_price);
        if size == current_size
            && price == order.limit_price
            && (order.order_type != OrderType::StopLimit || stop == order.stop_price)
        {
            return Err(BrokerError::invalid("That is how the order already is."));
        }
        // Every figure of the order is sent, so the new order is exactly what was reviewed.
        let mut body = serde_json::Map::new();
        body.insert("qty".into(), json!(size.to_string()));
        let Some(price) = price else {
            return Err(BrokerError::invalid("This order has no price to change."));
        };
        body.insert("limit_price".into(), json!(price.to_string()));
        if order.order_type == OrderType::StopLimit {
            let Some(stop) = stop else {
                return Err(BrokerError::invalid("This order has no stop price."));
            };
            body.insert("stop_price".into(), json!(stop.to_string()));
        }
        // The answer is the new order, under a new id: the old one ends `replaced`. Accepted is
        // not applied: a fill that gets there first rejects the replacement, and both are told
        // on the stream and read again.
        let answer = self.api.change(&path, &Value::Object(body))?;
        let unconfirmed = || {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Alpaca accepted the change but did not say which order replaces this one. It must be read again.",
            )
        };
        let dto: OrderDto = object_of(answer).ok_or_else(unconfirmed)?;
        if !mapping::is_order_id(&dto.id) {
            return Err(unconfirmed());
        }
        Ok(EditOutcome::ReplacedAtomically(OrderId::new(dto.id)))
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
            text: format!("The size must be at least {}.", minimum.normalize()),
        },
        EditIssue::SizeBelowFilled => Problem {
            code: Some("SIZE_BELOW_FILLED".to_owned()),
            text: "The size cannot be less than what has already filled.".to_owned(),
        },
    }
}
