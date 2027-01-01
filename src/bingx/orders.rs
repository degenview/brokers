//! Order operations on a BingX connection: preview, place, cancel, and reading orders and fills.
//!
//! BingX finds and cancels an order by market and number, so an order's id here is
//! `BTC-USDT:1797949790285123456` (see [`super::mapping::compound_id`]). Open orders can be listed
//! for every market at once; trades cannot (`myTrades` needs a market), so the markets the account
//! is known to use are asked for one by one (see [`BingxConnection::do_fills`]).
//!
//! BingX has no call that changes an order in place (its cancel-and-replace is not used), and no
//! call that checks an order without placing it.

use rust_decimal::Decimal;
use serde_json::Value;

use super::connection::{BingxConnection, Rates, decode, unreadable};
use super::mapping::{compound_id, fill_from, live_order, order_params, wire_client_id};
use super::wire::{FillList, OrderDto, OrderList};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::{
    CancelOutcome, CancelResult, FillFilter, HistoryFilter, OrderPreview, Page, PlacedOrder,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    ProductId, Side, TimeInForce,
};

const ORDER: &str = "/openApi/spot/v1/trade/order";
const CANCEL: &str = "/openApi/spot/v1/trade/cancel";
const QUERY: &str = "/openApi/spot/v1/trade/query";
const OPEN_ORDERS: &str = "/openApi/spot/v1/trade/openOrders";
const HISTORY: &str = "/openApi/spot/v1/trade/historyOrders";
const MY_TRADES: &str = "/openApi/spot/v1/trade/myTrades";

/// The most BingX lists in one page of order history.
const MAX_HISTORY_PAGE: u32 = 100;
const DEFAULT_PAGE: u32 = 50;
/// BingX lists at most this many orders by page and page size together.
const HISTORY_DEPTH: u32 = 10_000;
/// The most trades BingX lists in one answer.
const MAX_FILL_PAGE: u32 = 1000;
const DEFAULT_FILLS: u32 = 100;
/// How many markets are asked for trades when no market is named.
const MAX_FILL_MARKETS: usize = 8;
/// How many pages of history a search for one order reads at most.
const MAX_SEARCH_PAGES: u32 = 20;
/// How far before an order's own time a lookup by client id starts, in milliseconds.
const LOOKBACK_MS: i64 = 120_000;

/// What an order is expected to come to, from the prices at hand. All of it an estimate: BingX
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

fn page_size(asked: u32, most: u32, default: u32) -> u32 {
    if asked == 0 { default } else { asked }.clamp(1, most)
}

/// The order `matches` picks out of one list. A row that is there but cannot be read is an error:
/// it may be the very order, so the list is not evidence that the order is absent.
fn read_row(orders: &[OrderDto], matches: impl Fn(&OrderDto) -> bool) -> Result<Option<LiveOrder>> {
    orders
        .iter()
        .find(|dto| matches(dto))
        .map(|dto| live_order(dto).ok_or_else(|| unreadable("an order")))
        .transpose()
}

impl BingxConnection {
    /// BingX cannot check an order without placing it, so a preview is the figures worked out here
    /// from the best prices and the market's fee rates. The market's own rules are checked before
    /// (the model validates a draft against them) and by BingX when the order is sent.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        // An order that cannot be made at all is said so now, not when it is sent.
        order_params(draft, None)?;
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
        // Nothing is sent when the key cannot trade, or under an id BingX would not take: it could
        // not be looked up either.
        if let Some(reason) = self.block_reason() {
            return Err(BrokerError::new(
                ErrorKind::Permission,
                format!("{reason} Nothing was sent."),
            ));
        }
        let Some(wire_id) = wire_client_id(client_id.as_str()) else {
            return Err(BrokerError::invalid(
                "This order's id is not one BingX accepts. Nothing was sent.",
            ));
        };
        let params = order_params(draft, Some(&wire_id))?;
        let fields: Vec<(&str, &str)> = params
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let data = self.api.write(ORDER, &fields)?;
        // BingX answered "accepted"; from here a reply without the order's number still means it
        // may have acted.
        let ack: OrderDto = serde_json::from_value(data).unwrap_or_default();
        let number = ack.order_id.trim();
        if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "BingX accepted the order but did not say which one. It must be looked up.",
            ));
        }
        self.remember(draft.product.as_str());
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
                "This is not an order that BingX listed.".to_owned(),
            ));
        };
        match self
            .api
            .write(CANCEL, &[("symbol", &symbol), ("orderId", &number)])
        {
            // Accepted is not cancelled: the order's own state says when it is.
            Ok(_) => Ok(CancelOutcome::Requested),
            // BingX answers a cancel of an order that is not open with 100404, or with 100400
            // (its documentation says so): reading the order says which it was.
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

    /// The orders of one list answer.
    fn read_orders(&self, path: &str, query: &[(&str, &str)]) -> Result<(Vec<OrderDto>, Value)> {
        let data = self.api.read(path, query)?;
        let list: OrderList = decode(data.clone(), "the orders")?;
        for dto in &list.orders {
            if !dto.symbol.is_empty() {
                self.remember(&dto.symbol);
            }
        }
        Ok((list.orders, data))
    }

    pub(super) fn do_order(&self, id: &OrderId) -> Result<LiveOrder> {
        let Some((symbol, number)) = Self::parse_id(id) else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that BingX listed.",
            ));
        };
        let data = self
            .api
            .read(QUERY, &[("symbol", &symbol), ("orderId", &number)])?;
        let dto: OrderDto = decode(data, "an order")?;
        let order = live_order(&dto).ok_or_else(|| unreadable("an order"))?;
        self.remember(&symbol);
        Ok(order)
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let (orders, _) = self.read_orders(OPEN_ORDERS, &[])?;
        Ok(orders.iter().filter_map(live_order).collect())
    }

    /// The order placed under `client_id`, in one market or in any: asked for by its id when the
    /// market is known, else (and when that finds nothing) among the open orders and the history.
    /// "No such order" is answered only when every list was read to the end (or back past the time
    /// the order was sent) and none has it: a list that could not be read, or that came back
    /// without its orders, is an error, because the order may be in it.
    pub(super) fn do_find(
        &self,
        client_id: &ClientOrderId,
        product: Option<&ProductId>,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let Some(wire) = wire_client_id(client_id.as_str()) else {
            return Ok(None);
        };
        if let Some(product) = product {
            match self.api.read(
                QUERY,
                &[("symbol", product.as_str()), ("clientOrderId", &wire)],
            ) {
                Ok(data) => {
                    let dto: OrderDto = decode(data, "an order")?;
                    if dto.client_order_id == wire {
                        return live_order(&dto)
                            .map(Some)
                            .ok_or_else(|| unreadable("an order"));
                    }
                }
                // Not there, or not answerable the way the documentation says: the lists decide.
                Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::Invalid) => {}
                Err(error) => return Err(error),
            }
        }
        let symbol: Vec<(&str, &str)> = product
            .map(|p| ("symbol", p.as_str()))
            .into_iter()
            .collect();
        let (open, _) = self.read_orders(OPEN_ORDERS, &symbol)?;
        if let Some(found) = read_row(&open, |dto| dto.client_order_id == wire)? {
            return Ok(Some(found));
        }
        let horizon = since_ms.saturating_sub(LOOKBACK_MS).max(0);
        let start = horizon.to_string();
        let size = MAX_HISTORY_PAGE.to_string();
        for page in 1..=MAX_SEARCH_PAGES {
            let index = page.to_string();
            let mut query = vec![
                ("pageIndex", index.as_str()),
                ("pageSize", size.as_str()),
                ("startTime", start.as_str()),
            ];
            query.extend(symbol.iter().copied());
            let (rows, data) = self.read_orders(HISTORY, &query)?;
            if let Some(found) = read_row(&rows, |dto| dto.client_order_id == wire)? {
                return Ok(Some(found));
            }
            if !more_pages(&data, page, MAX_HISTORY_PAGE, rows.len()) {
                return Ok(None);
            }
        }
        // Better no answer than "not there" from a list not read to its end.
        Err(BrokerError::new(
            ErrorKind::Transient,
            "BingX has too many orders to search for this one.",
        ))
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        let size = page_size(filter.limit, MAX_HISTORY_PAGE, DEFAULT_PAGE);
        let page: u32 = match cursor.filter(|c| !c.is_empty()) {
            Some(text) => text.parse().ok().filter(|page| *page >= 1).ok_or_else(|| {
                BrokerError::invalid("That page marker does not belong to this list of orders.")
            })?,
            None => 1,
        };
        let empty = Page {
            items: Vec::new(),
            next_cursor: None,
        };
        if page.saturating_mul(size) > HISTORY_DEPTH {
            return Ok(empty);
        }
        // History holds finished orders only.
        let wanted =
            |status: OrderStatus| filter.statuses.is_empty() || filter.statuses.contains(&status);
        if !(wanted(OrderStatus::Filled)
            || wanted(OrderStatus::Cancelled)
            || wanted(OrderStatus::Failed))
        {
            return Ok(empty);
        }
        let named = match filter.statuses.as_slice() {
            [OrderStatus::Filled] => Some("FILLED"),
            [OrderStatus::Cancelled] => Some("CANCELED"),
            [OrderStatus::Failed] => Some("FAILED"),
            _ => None,
        };
        let index = page.to_string();
        let size_text = size.to_string();
        let begin = filter.start_ms.map(|ms| ms.max(0).to_string());
        let finish = filter.end_ms.map(|ms| ms.max(0).to_string());
        let mut query = vec![
            ("pageIndex", index.as_str()),
            ("pageSize", size_text.as_str()),
        ];
        if let Some(product) = &filter.product {
            query.push(("symbol", product.as_str()));
        }
        if let Some(begin) = &begin {
            query.push(("startTime", begin));
        }
        if let Some(finish) = &finish {
            query.push(("endTime", finish));
        }
        if let Some(status) = named {
            query.push(("status", status));
        }
        let (rows, data) = self.read_orders(HISTORY, &query)?;
        let more = more_pages(&data, page, size, rows.len());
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
            next_cursor: (more && (page + 1).saturating_mul(size) <= HISTORY_DEPTH)
                .then(|| (page + 1).to_string()),
        })
    }

    /// The markets whose trades are asked for when none is named: the ones the account is known to
    /// use (orders placed, open or in the newest history), the most recent first.
    fn fill_markets(&self) -> Result<Vec<String>> {
        let mut markets = self.active_markets();
        if markets.len() < MAX_FILL_MARKETS {
            self.read_orders(OPEN_ORDERS, &[])?;
            let size = MAX_HISTORY_PAGE.to_string();
            self.read_orders(HISTORY, &[("pageSize", size.as_str())])?;
            markets = self.active_markets();
        }
        markets.truncate(MAX_FILL_MARKETS);
        Ok(markets)
    }

    /// Trades, newest first. BingX lists them per market, so a request that names an order or a
    /// market asks that one, and any other asks the markets the account is known to use
    /// ([`BingxConnection::fill_markets`]). Only the latest trades of each market are listed (BingX's
    /// paging by trade number was not checked): a list is never continued with a cursor.
    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        _cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        let limit = page_size(filter.limit, MAX_FILL_PAGE, DEFAULT_FILLS);
        let (markets, order): (Vec<String>, Option<String>) = match &filter.order {
            Some(id) => match Self::parse_id(id) {
                Some((symbol, number)) => (vec![symbol], Some(number)),
                // Not an order BingX listed: it has no fills.
                None => {
                    return Ok(Page {
                        items: Vec::new(),
                        next_cursor: None,
                    });
                }
            },
            None => match &filter.product {
                Some(product) => (vec![product.as_str().to_owned()], None),
                None => (self.fill_markets()?, None),
            },
        };
        let limit_text = limit.to_string();
        let begin = filter.start_ms.map(|ms| ms.max(0).to_string());
        let finish = filter.end_ms.map(|ms| ms.max(0).to_string());
        let mut items: Vec<LiveFill> = Vec::new();
        for symbol in &markets {
            let mut query = vec![("symbol", symbol.as_str()), ("limit", limit_text.as_str())];
            if let Some(number) = &order {
                query.push(("orderId", number));
            }
            if let Some(begin) = &begin {
                query.push(("startTime", begin));
            }
            if let Some(finish) = &finish {
                query.push(("endTime", finish));
            }
            let list: FillList = decode(self.api.read(MY_TRADES, &query)?, "the trades")?;
            let listing = self.listing_of(symbol);
            items.extend(list.fills.iter().filter_map(|dto| {
                fill_from(
                    dto,
                    listing.as_ref().map(|l| l.base.as_str()),
                    listing.as_ref().map(|l| l.quote.as_str()),
                )
            }));
        }
        // Newest first by when the trade happened.
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        items.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(Page {
            items,
            next_cursor: None,
        })
    }
}

/// Whether a page of history that was `rows` long is followed by another: BingX's own `total`
/// when it gives one, else a full page.
fn more_pages(data: &Value, page: u32, size: u32, rows: usize) -> bool {
    match data.get("total").and_then(|total| {
        total
            .as_u64()
            .or_else(|| total.as_str().and_then(|text| text.trim().parse().ok()))
    }) {
        Some(total) => u64::from(page) * u64::from(size) < total,
        None => rows >= usize::try_from(size).unwrap_or(usize::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::OrderKind;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn limit(side: Side, price: &str, tif: TimeInForce, post_only: bool) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTC-USDT"),
            side,
            kind: OrderKind::Limit {
                base_size: d("0.01"),
                price: d(price),
                tif,
                post_only,
            },
            approved: Default::default(),
            reduce_only: false,
        }
    }

    const RATES: Rates = Rates {
        maker: Decimal::from_parts(1, 0, 0, false, 3),
        taker: Decimal::from_parts(2, 0, 0, false, 3),
    };

    #[test]
    fn a_resting_buy_pays_the_maker_rate_and_a_crossing_one_the_taker_rate() {
        let bid = Some(d("99"));
        let ask = Some(d("100"));
        let resting = estimate(
            &limit(Side::Buy, "90", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&RATES),
        );
        assert_eq!(resting.quote, Some(d("0.90")));
        assert_eq!(resting.fees, Some(d("0.00090")));
        assert_eq!(resting.total, Some(d("0.90090")));
        let crossing = estimate(
            &limit(Side::Buy, "101", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&RATES),
        );
        assert_eq!(crossing.fees, Some(d("0.00202")));
        let post = estimate(
            &limit(Side::Buy, "101", TimeInForce::GoodTilCancelled, true),
            bid,
            ask,
            Some(&RATES),
        );
        assert_eq!(post.fees, Some(d("0.00101")));
    }

    #[test]
    fn a_sale_nets_the_fee_off_and_no_rates_means_no_figures_for_them() {
        let sale = estimate(
            &limit(Side::Sell, "100", TimeInForce::ImmediateOrCancel, false),
            Some(d("99")),
            Some(d("100")),
            Some(&RATES),
        );
        assert_eq!(sale.total, Some(d("1.00") - d("0.00200")));
        let unknown = estimate(
            &limit(Side::Buy, "90", TimeInForce::GoodTilCancelled, false),
            None,
            None,
            None,
        );
        assert_eq!((unknown.fees, unknown.total), (None, None));
        assert_eq!(unknown.quote, Some(d("0.90")));
    }

    #[test]
    fn a_market_buy_by_amount_is_worked_out_at_the_ask() {
        let draft = OrderDraft {
            product: ProductId::new("BTC-USDT"),
            side: Side::Buy,
            kind: OrderKind::Market {
                size: OrderSize::Quote(d("250")),
            },
            approved: Default::default(),
            reduce_only: false,
        };
        let figures = estimate(&draft, Some(d("99")), Some(d("100")), Some(&RATES));
        assert_eq!(figures.quote, Some(d("250")));
        assert_eq!(figures.base, Some(d("2.5")));
        assert_eq!(figures.fees, Some(d("0.500")));
    }

    #[test]
    fn history_continues_while_the_total_says_so() {
        let data = serde_json::json!({"total": 230});
        assert!(more_pages(&data, 1, 100, 100));
        assert!(more_pages(&data, 2, 100, 100));
        assert!(!more_pages(&data, 3, 100, 30));
        // No total: a full page may be followed by another, a short one is the last.
        let none = serde_json::json!({});
        assert!(more_pages(&none, 1, 100, 100));
        assert!(!more_pages(&none, 1, 100, 99));
    }

    #[test]
    fn page_sizes_are_clamped_to_what_bingx_allows() {
        assert_eq!(page_size(0, 100, 50), 50);
        assert_eq!(page_size(500, 100, 50), 100);
        assert_eq!(page_size(7, 100, 50), 7);
    }
}
