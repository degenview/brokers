//! Order operations on a tastytrade connection: preview (tastytrade's own dry run), place, cancel,
//! change, and reading orders and fills.

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::connection::{TastytradeConnection, items_of, object_of, unreadable};
use super::mapping::{self, client_id_ok, fills_from, order_body, order_from};
use super::wire::{DryRunDto, NoteDto, OrderDto, text};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::edit::{EditIssue, edit_issues};
use crate::model::orders::{
    CancelOutcome, CancelResult, EditOutcome, EditPreview, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder, Problem,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderStatus, OrderType,
    ProductId, Side, TimeInForce,
};
use crate::time::format_rfc3339_ms;

/// The most tastytrade lists in one page of orders.
const MAX_ORDER_PAGE: u32 = 200;
const DEFAULT_PAGE: u32 = 50;
/// How far back orders and fills are listed when no start is asked for.
const HISTORY_MS: i64 = 365 * DAY_MS;
const DAY_MS: i64 = 24 * 3600 * 1000;
/// The most orders `orders/live` lists in one page, and how many pages are read before the list is
/// given up on: today's orders in every status, so a busy day has more than one page.
const LIVE_PAGE: &str = "200";
const MAX_LIVE_PAGES: u32 = 25;
/// How many pages are searched for an unconfirmed order before the answer is "cannot say".
const MAX_FIND_PAGES: u32 = 10;

fn page_size(asked: u32) -> u32 {
    if asked == 0 { DEFAULT_PAGE } else { asked }.clamp(1, MAX_ORDER_PAGE)
}

/// The day a list starts at. tastytrade reads it in US Eastern time, so a day is taken off.
fn start_date(ms: i64) -> String {
    let text = format_rfc3339_ms(ms.saturating_sub(DAY_MS).max(0));
    text.chars().take(10).collect()
}

fn notes(list: &[NoteDto]) -> impl Iterator<Item = (Option<String>, String)> + '_ {
    list.iter().filter_map(|note| {
        let message = note.message.clone().filter(|m| !m.is_empty())?;
        Some((note.code.clone(), message))
    })
}

/// One page of the account's orders, newest first.
struct OrderPage {
    rows: Vec<OrderDto>,
    /// Whether tastytrade has a further page.
    more: bool,
}

impl TastytradeConnection {
    fn order_rows(&self, query: &[(&str, &str)], page: u32, size: u32) -> Result<OrderPage> {
        let offset = page.to_string();
        let per_page = size.to_string();
        let mut query = query.to_vec();
        query.push(("sort", "Desc"));
        query.push(("per-page", &per_page));
        query.push(("page-offset", &offset));
        let reply = self.api.full_read(&self.path("orders"), &query)?;
        let rows = reply
            .get("data")
            .and_then(items_of)
            .ok_or_else(|| unreadable(self.env.label, "the orders"))?;
        let more = reply
            .get("pagination")
            .and_then(|p| p.get("total-pages"))
            .and_then(Value::as_u64)
            .ok_or_else(|| unreadable(self.env.label, "the orders"))?
            > u64::from(page) + 1;
        Ok(OrderPage { rows, more })
    }

    /// Every page of today's orders. A page missing would hide a working order.
    fn live_rows(&self) -> Result<Vec<OrderDto>> {
        let path = self.path("orders/live");
        let mut rows: Vec<OrderDto> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for page in 0..MAX_LIVE_PAGES {
            let offset = page.to_string();
            let reply = self
                .api
                .full_read(&path, &[("per-page", LIVE_PAGE), ("page-offset", &offset)])?;
            let found: Vec<OrderDto> = reply
                .get("data")
                .and_then(items_of)
                .ok_or_else(|| unreadable(self.env.label, "the open orders"))?;
            // An order placed between two pages moves one row onto the next.
            rows.extend(
                found
                    .into_iter()
                    .filter(|row| text(&row.id).is_none_or(|id| seen.insert(id))),
            );
            let pages = reply
                .get("pagination")
                .and_then(|p| p.get("total-pages"))
                .and_then(Value::as_u64)
                .unwrap_or(1);
            if u64::from(page) + 1 >= pages {
                return Ok(rows);
            }
        }
        Err(BrokerError::new(
            ErrorKind::Transient,
            format!(
                "{} has more orders today than can be read at once.",
                self.env.label
            ),
        ))
    }

    fn order_path(&self, id: &OrderId) -> Option<String> {
        mapping::is_order_id(id.as_str()).then(|| self.path(&format!("orders/{id}")))
    }

    fn not_listed(&self) -> BrokerError {
        BrokerError::new(
            ErrorKind::NotFound,
            format!("{} has no such order.", self.env.label),
        )
    }

    fn row(&self, id: &OrderId) -> Result<OrderDto> {
        let path = self.order_path(id).ok_or_else(|| self.not_listed())?;
        object_of(self.api.read(&path, &[])?).ok_or_else(|| self.not_listed())
    }

    /// The dry run of `body` at `path`: its figures, or the problems tastytrade names.
    fn checked(
        &self,
        path: &str,
        body: &Value,
        problems: &mut Vec<Problem>,
    ) -> Result<Option<DryRunDto>> {
        match self.api.dry_run(path, body) {
            Ok(data) => {
                let dto: DryRunDto =
                    object_of(data).ok_or_else(|| unreadable(self.env.label, "the order check"))?;
                problems.extend(notes(&dto.errors).map(|(code, text)| Problem {
                    code,
                    text: self.api.safe(&text),
                }));
                Ok(Some(dto))
            }
            Err(error) if matches!(error.kind, ErrorKind::Rejected | ErrorKind::Permission) => {
                problems.push(Problem {
                    code: error.code.clone(),
                    text: error.to_string(),
                });
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn best_prices(&self, product: &ProductId) -> (Option<Decimal>, Option<Decimal>) {
        match Connection::quote(self, product) {
            Ok(quote) => (quote.bid, quote.ask),
            Err(_) => (None, None),
        }
    }

    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        let mut preview = OrderPreview::default();
        // An order that cannot be made at all is said so without asking anyone.
        let body = match order_body(draft, "preview") {
            Ok(mut body) => {
                if let Value::Object(map) = &mut body {
                    map.remove("external-identifier");
                }
                Some(body)
            }
            Err(error) => {
                preview.problems.push(Problem {
                    code: None,
                    text: error.to_string(),
                });
                None
            }
        };
        if let Some(reason) = self.block_reason() {
            preview.problems.push(Problem {
                code: Some("ACCOUNT_BLOCKED".to_owned()),
                text: reason.to_owned(),
            });
        }
        let (bid, ask) = self.best_prices(&draft.product);
        let price = draft.working_price().or(match draft.side {
            Side::Buy => ask,
            Side::Sell => bid,
        });
        let size = draft.base_size();
        let value = size.zip(price).and_then(|(s, p)| s.checked_mul(p));
        preview.base_size = size;
        preview.quote_size = value;
        preview.best_bid = bid;
        preview.best_ask = ask;
        preview.estimated_average_price = price;

        if let Some(body) = body.filter(|_| self.block_reason().is_none())
            && let Some(dto) =
                self.checked(&self.path("orders/dry-run"), &body, &mut preview.problems)?
        {
            preview.fees = dto.fee_calculation.and_then(|f| f.cost());
            preview.warnings = notes(&dto.warnings)
                .map(|(_, text)| self.api.safe(&text))
                .collect();
        }
        // Fees are paid on top of a purchase and out of a sale.
        let fees = preview.fees.unwrap_or(Decimal::ZERO);
        preview.order_total = value.map(|value| match draft.side {
            Side::Buy => value + fees,
            Side::Sell => value - fees,
        });
        if matches!(draft.kind, OrderKind::Market { .. }) && price.is_some() {
            preview.warnings.push(
                "A market order fills at the price the market has when it reaches it.".to_owned(),
            );
        }
        Ok(preview)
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
                "This order's id cannot be used. Nothing was sent.",
            ));
        }
        let body = order_body(draft, client_id.as_str())?;
        // Only a stock or ETF that tastytrade lists is traded here: this is the one door every
        // order goes through.
        self.require_listed(&draft.product)?;
        let data = self.api.place(&self.path("orders"), &body)?;
        // Accepted: from here a reply without the order's id still means it may have acted.
        let id = data
            .get("order")
            .and_then(|order| order.get("id"))
            .and_then(text)
            .filter(|id| mapping::is_order_id(id))
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    format!(
                        "{} accepted the order but did not say which one. It must be looked up.",
                        self.env.label
                    ),
                )
            })?;
        Ok(PlacedOrder {
            order_id: OrderId::new(id),
            product: draft.product.clone(),
            side: draft.side,
        })
    }

    fn require_listed(&self, product: &ProductId) -> Result<()> {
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

    /// One cancel. An `Err` means the request as a whole cannot go on (the sign-in, the rate
    /// limit); what became of this one order is an `Ok`.
    fn cancel_one(&self, id: &OrderId) -> Result<CancelOutcome> {
        let Some(path) = self.order_path(id) else {
            return Ok(CancelOutcome::Rejected(format!(
                "This is not an order that {} listed.",
                self.env.label
            )));
        };
        match self.api.cancel(&path) {
            // Accepted is not cancelled: the order's own state says when it is.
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
                OrderStatus::EditQueued => CancelOutcome::BeingReplaced,
                _ => CancelOutcome::Rejected(refusal.to_string()),
            },
            // Only tastytrade's own "not found" (with its error code) says the order is absent.
            Err(error) if error.kind == ErrorKind::NotFound && error.code.is_some() => {
                CancelOutcome::NotFound
            }
            Err(_) => CancelOutcome::Rejected(refusal.to_string()),
        }
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        order_from(&self.row(id)?).ok_or_else(|| self.not_listed())
    }

    pub(super) fn do_replacement_of(&self, order: &LiveOrder) -> Result<Option<OrderId>> {
        Ok(text(&self.row(&order.id)?.replacing_order_id)
            .filter(|id| mapping::is_order_id(id) && id != "0")
            .map(OrderId::new))
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        // "Live" orders are those of the day and older ones still working.
        Ok(self
            .live_rows()?
            .iter()
            .filter_map(order_from)
            .filter(|order| order.status.is_working())
            .collect())
    }

    /// The order placed under `client_id`. tastytrade has no lookup by it, so the lists are read.
    /// "No such order" is answered only when every list was read to its end.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        if !client_id_ok(client_id.as_str()) {
            return Ok(None);
        }
        let matching = |rows: &[OrderDto]| {
            rows.iter()
                .find(|row| row.external_identifier.as_deref() == Some(client_id.as_str()))
                .and_then(order_from)
        };
        if let Some(order) = matching(&self.live_rows()?) {
            return Ok(Some(order));
        }
        let start = start_date(since_ms);
        for page in 0..MAX_FIND_PAGES {
            let found = self.order_rows(&[("start-date", &start)], page, MAX_ORDER_PAGE)?;
            if let Some(order) = matching(&found.rows) {
                return Ok(Some(order));
            }
            if !found.more {
                return Ok(None);
            }
        }
        Err(BrokerError::new(
            ErrorKind::Transient,
            format!(
                "{} has too many orders to search. This one is not treated as missing.",
                self.env.label
            ),
        ))
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let page: u32 = cursor.and_then(|c| c.parse().ok()).unwrap_or(0);
        let start = start_date(
            filter
                .start_ms
                .unwrap_or_else(|| self.clock.now_ms().saturating_sub(HISTORY_MS)),
        );
        let mut query = vec![("start-date", start.as_str())];
        if let Some(product) = &filter.product {
            query.push(("underlying-symbol", product.as_str()));
        }
        let found = self.order_rows(&query, page, page_size(filter.limit))?;
        let items = found
            .rows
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
        Ok(Page {
            items,
            next_cursor: found.more.then(|| (page + 1).to_string()),
        })
    }

    /// Fills are listed on the orders they belong to.
    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let wanted = |fill: &LiveFill| {
            filter.product.as_ref().is_none_or(|p| p == &fill.product)
                && filter.start_ms.is_none_or(|start| fill.time_ms >= start)
                && filter.end_ms.is_none_or(|end| fill.time_ms < end)
        };
        let (rows, next_cursor) = match &filter.order {
            Some(order) if !mapping::is_order_id(order.as_str()) => (Vec::new(), None),
            Some(order) => (vec![self.row(order)?], None),
            None => {
                let page: u32 = cursor.and_then(|c| c.parse().ok()).unwrap_or(0);
                // An order may fill long after it was placed, so the list reaches further back
                // than the fills asked for.
                let start = start_date(self.clock.now_ms().saturating_sub(HISTORY_MS));
                let found =
                    self.order_rows(&[("start-date", &start)], page, page_size(filter.limit))?;
                (found.rows, found.more.then(|| (page + 1).to_string()))
            }
        };
        let mut items: Vec<LiveFill> = rows.iter().flat_map(fills_from).filter(wanted).collect();
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(Page { items, next_cursor })
    }

    /// Why an order cannot be changed here, before anything is read or sent. tastytrade's edit
    /// takes a new price and nothing else.
    fn check_editable(order: &LiveOrder, change: &OrderChange) -> Result<()> {
        if !matches!(order.order_type, OrderType::Limit | OrderType::StopLimit) {
            return Err(BrokerError::unsupported(
                "Only limit and stop-limit orders are changed here. Cancel this one and place a new one.",
            ));
        }
        if order.status != OrderStatus::Open {
            return Err(BrokerError::unsupported(
                "An order that has not reached the market yet, or is being changed or cancelled, cannot be changed. Wait for it to settle.",
            ));
        }
        if !matches!(
            order.tif,
            Some(TimeInForce::Day | TimeInForce::GoodTilCancelled)
        ) {
            return Err(BrokerError::unsupported(
                "This order's duration is not one that is changed here. Change it at the broker.",
            ));
        }
        let resized = change
            .size
            .is_some_and(|size| order.size.is_none_or(|current| current.amount() != size));
        let restopped = change
            .stop_price
            .is_some_and(|stop| order.stop_price != Some(stop));
        if resized || restopped {
            return Err(BrokerError::unsupported(
                "Only the price of an order can be changed. Cancel this one and place a new one.",
            ));
        }
        if change.price.is_none_or(|p| order.limit_price == Some(p)) {
            return Err(BrokerError::invalid("That is how the order already is."));
        }
        Ok(())
    }

    fn edit_body(order: &LiveOrder, price: Decimal) -> Result<Value> {
        let tif = mapping::tif_text(order.tif.unwrap_or(TimeInForce::Day))?;
        let mut body = Map::new();
        body.insert("time-in-force".into(), json!(tif));
        body.insert("price".into(), json!(price.to_string()));
        body.insert(
            "price-effect".into(),
            json!(mapping::price_effect(order.side)),
        );
        if order.order_type == OrderType::StopLimit {
            let stop = order
                .stop_price
                .ok_or_else(|| BrokerError::invalid("This order has no stop price."))?;
            body.insert("order-type".into(), json!("Stop Limit"));
            body.insert("stop-trigger".into(), json!(stop.to_string()));
        } else {
            body.insert("order-type".into(), json!("Limit"));
        }
        Ok(Value::Object(body))
    }

    pub(super) fn do_preview_edit(
        &self,
        order: &LiveOrder,
        change: &OrderChange,
    ) -> Result<EditPreview> {
        Self::check_editable(order, change)?;
        let spec = Connection::product(self, &order.product)?;
        let mut problems: Vec<Problem> = edit_issues(order, change, &spec)
            .into_iter()
            .map(|issue| issue_problem(&issue))
            .collect();
        let price = change.price.or(order.limit_price);
        let path = self
            .order_path(&order.id)
            .ok_or_else(|| self.not_listed())?;
        let mut fees = None;
        if problems.is_empty()
            && let Some(price) = price
            && let Some(dto) = self.checked(
                &format!("{path}/dry-run"),
                &Self::edit_body(order, price)?,
                &mut problems,
            )?
        {
            fees = dto.fee_calculation.and_then(|f| f.cost());
        }
        let (bid, ask) = self.best_prices(&order.product);
        let size = order.size.map(|size| size.amount());
        let value = size.zip(price).and_then(|(s, p)| s.checked_mul(p));
        Ok(EditPreview {
            order_total: value,
            fees,
            base_size: size,
            quote_size: value,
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
        let path = self
            .order_path(&order.id)
            .ok_or_else(|| self.not_listed())?;
        let Some(price) = change.price else {
            return Err(BrokerError::invalid("There is nothing to change."));
        };
        // The answer is the new order. A fill of the old one that gets there first stops the
        // replacement, and both are told on the stream and read again.
        let data = self.api.change(&path, &Self::edit_body(order, price)?)?;
        let id = data
            .get("id")
            .and_then(text)
            .filter(|id| mapping::is_order_id(id))
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    format!(
                        "{} accepted the change but did not say which order it is now. It must be read again.",
                        self.env.label
                    ),
                )
            })?;
        Ok(if id == order.id.as_str() {
            EditOutcome::Native
        } else {
            EditOutcome::ReplacedAtomically(OrderId::new(id))
        })
    }
}

fn issue_problem(issue: &EditIssue) -> Problem {
    let (code, text) = match issue {
        EditIssue::PriceOffIncrement {
            increment,
            nearest_below,
        } => (
            "PRICE_OFF_INCREMENT",
            format!(
                "The price must be a multiple of {}. The nearest below is {}.",
                increment.normalize(),
                nearest_below.normalize()
            ),
        ),
        EditIssue::SizeOffIncrement { increment } => (
            "SIZE_OFF_INCREMENT",
            format!("The size must be a multiple of {}.", increment.normalize()),
        ),
        EditIssue::SizeBelowMinimum { minimum } => (
            "SIZE_BELOW_MINIMUM",
            format!("The size must be at least {}.", minimum.normalize()),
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
