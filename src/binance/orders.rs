//! Order operations on a Binance connection: preview, place, cancel, and reading orders and trades.
//!
//! Binance finds, cancels and lists orders **per market**, so an order's id here is
//! `SYMBOL:number` (see [`super::mapping::compound_id`]), and lists that name no market are read
//! for the markets the account has been seen to use in this session.

use rust_decimal::Decimal;

use super::connection::{BinanceConnection, CommissionRates, decode, unreadable};
use super::mapping::{
    compound_id, execution_from, fill_from, order_from, order_params, split_id, translate,
};
use super::wire::{OrderDto, PlaceResponse, TradeDto};
use crate::adapter::Connection;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::{
    CancelOutcome, CancelResult, Executions, FillFilter, HistoryFilter, OrderPreview, Page,
    PlacedOrder, Problem,
};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    ProductId, Side, TimeInForce,
};

/// The most Binance lists in one answer, for orders and for trades.
const MAX_PAGE: u32 = 1000;
const DEFAULT_PAGE: u32 = 100;

/// Binance's codes for "something went wrong inside and the outcome is unknown".
/// Binance refuses a time range of more than 24 hours on `allOrders` and `myTrades`.
const DAY_MS: i64 = 86_400_000;
/// How many days back a longer range is walked: each is a request of its own.
const MAX_WINDOWS: usize = 7;

/// The time range split into windows Binance accepts, newest first, at most [`MAX_WINDOWS`]. A
/// range with one end, or none, is sent as it is. Binance bounds it itself.
pub(super) fn windows(start: Option<i64>, end: Option<i64>) -> Vec<(Option<i64>, Option<i64>)> {
    let (Some(start), Some(end)) = (start, end) else {
        return vec![(start, end)];
    };
    let mut out = Vec::new();
    let mut high = end;
    while high >= start && out.len() < MAX_WINDOWS {
        let low = (high - DAY_MS + 1).max(start);
        out.push((Some(low), Some(high)));
        if low <= start {
            break;
        }
        high = low - 1;
    }
    if out.is_empty() {
        out.push((Some(start), Some(end)));
    }
    out
}

const UNKNOWN_OUTCOME_CODES: [&str; 2] = ["-1006", "-1007"];

fn as_query<'a>(params: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
    params.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

/// What an order is expected to come to, from the prices at hand. All of it an estimate: Binance
/// states none of it.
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
    rates: Option<&CommissionRates>,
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
        ) => (price.map(|p| *amount / p), Some(*amount)),
        (_, Some(price)) => {
            let base = draft.base_size();
            (base, base.map(|b| b * price))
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
        (Some(rates), Some(takes), Some(quote)) => {
            let own = if takes { rates.taker } else { rates.maker };
            let side = match draft.side {
                Side::Buy => rates.buyer,
                Side::Sell => rates.seller,
            };
            Some(quote * (own + side))
        }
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

impl BinanceConnection {
    /// Asks Binance to check the order without placing it (`/order/test` checks the market's
    /// filters and the signature, and places nothing). The figures that come with it are estimated
    /// here from the best prices and the account's commission rates: Binance does not preview them.
    pub(super) fn do_preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        let params = order_params(draft, None)?;
        let mut problems = Vec::new();
        match self
            .http
            .post_read_query("/api/v3/order/test", &as_query(&params))
        {
            Ok(_) => {}
            Err(error) => {
                let error = translate(error);
                if error.kind != ErrorKind::Rejected {
                    return Err(error);
                }
                problems.push(Problem {
                    code: error.code.clone(),
                    text: error.to_string(),
                });
            }
        }
        // The prices help the estimate and are not what the preview is for: without them it still
        // says whether Binance would take the order.
        let (bid, ask) = match self.quote(&draft.product) {
            Ok(quote) => (quote.bid, quote.ask),
            Err(_) => (None, None),
        };
        let figures = estimate(draft, bid, ask, self.rates().as_ref());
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
        })
    }

    pub(super) fn do_place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
    ) -> Result<PlacedOrder> {
        let mut params = order_params(draft, Some(client_id.as_str()))?;
        // Only the order's number is needed; its state arrives on the stream and by being read.
        params.push(("newOrderRespType", "ACK".to_owned()));
        let value = self
            .http
            .write_query("POST", "/api/v3/order", &as_query(&params))
            .map_err(|error| place_failure(translate(error)))?;
        // Binance answered; from here a reply we cannot understand still means it may have acted.
        let response: PlaceResponse = serde_json::from_value(value).map_err(|_| {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Binance's reply to the order could not be read. It may have been placed.",
            )
        })?;
        if response.order_id <= 0 {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Binance accepted the order but did not say which one. It must be looked up.",
            ));
        }
        let symbol = if response.symbol.is_empty() {
            draft.product.as_str()
        } else {
            response.symbol.as_str()
        };
        self.remember(symbol);
        Ok(PlacedOrder {
            order_id: OrderId::new(compound_id(symbol, response.order_id)),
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
        let Some((symbol, number)) = split_id(id.as_str()) else {
            return Ok(CancelOutcome::Rejected(
                "This is not an order that Binance listed.".to_owned(),
            ));
        };
        let number_text = number.to_string();
        let sent = self.http.write_query(
            "DELETE",
            "/api/v3/order",
            &[("symbol", symbol), ("orderId", number_text.as_str())],
        );
        let error = match sent {
            Ok(_) => return Ok(CancelOutcome::Requested),
            Err(error) => translate(error),
        };
        match (error.kind, error.code.as_deref()) {
            // "Unknown order sent": it is not open any more, or never was.
            (ErrorKind::Rejected, Some("-2011")) => Ok(self.why_not_open(id, &error)),
            (ErrorKind::Rejected, Some("-2013")) | (ErrorKind::NotFound, _) => {
                Ok(CancelOutcome::NotFound)
            }
            // "Execution status unknown": the cancel may have gone through.
            (ErrorKind::Rejected, Some(code)) if UNKNOWN_OUTCOME_CODES.contains(&code) => {
                Ok(CancelOutcome::Unknown(error.to_string()))
            }
            (ErrorKind::Rejected | ErrorKind::Invalid, _) => {
                Ok(CancelOutcome::Rejected(error.to_string()))
            }
            (ErrorKind::OutcomeUnknown, _) => Ok(CancelOutcome::Unknown(error.to_string())),
            _ => Err(error),
        }
    }

    /// Binance answers a cancel of an order that is no longer open with one error whatever became
    /// of it. Reading the order says whether it filled first.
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
        let Some((symbol, number)) = split_id(id.as_str()) else {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "This is not an order that Binance listed.",
            ));
        };
        let number_text = number.to_string();
        self.read_one(
            symbol,
            &[("symbol", symbol), ("orderId", number_text.as_str())],
        )?
        .ok_or_else(|| BrokerError::new(ErrorKind::NotFound, "Binance has no such order."))
    }

    /// The order of one market that `query` names, or `None` when Binance has no such order.
    fn read_one(&self, symbol: &str, query: &[(&str, &str)]) -> Result<Option<LiveOrder>> {
        match self.get("/api/v3/order", query) {
            Ok(value) => {
                let dto: OrderDto = decode(value, "the order")?;
                self.remember(symbol);
                order_from(&dto).map(Some).ok_or_else(|| {
                    BrokerError::new(
                        ErrorKind::Invalid,
                        "Binance sent an order that could not be read.",
                    )
                })
            }
            // -2013, "Order does not exist", is Binance's own answer. A bare 404 is a wrong path or
            // something in between, and says nothing about the order.
            Err(error)
                if error.kind == ErrorKind::Rejected && error.code.as_deref() == Some("-2013") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn do_find(
        &self,
        symbol: &str,
        client_id: &ClientOrderId,
    ) -> Result<Option<LiveOrder>> {
        self.read_one(
            symbol,
            &[
                ("symbol", symbol),
                ("origClientOrderId", client_id.as_str()),
            ],
        )
    }

    pub(super) fn do_open_orders(&self) -> Result<Vec<LiveOrder>> {
        let list: Vec<OrderDto> = decode(self.get("/api/v3/openOrders", &[])?, "the order list")?;
        let orders: Vec<LiveOrder> = list.iter().filter_map(order_from).collect();
        for order in &orders {
            self.remember(order.product.as_str());
        }
        Ok(orders)
    }

    /// Markets a list is read for: the one named, or else the ones the account has been seen to use.
    fn markets_for(&self, product: Option<&crate::model::types::ProductId>) -> Vec<String> {
        match product {
            Some(product) => vec![product.as_str().to_owned()],
            None => self.active_markets(),
        }
    }

    pub(super) fn do_order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        // Binance lists the latest orders of a market and has no older page to ask for.
        if cursor.is_some_and(|c| !c.is_empty()) {
            return Ok(Page {
                items: Vec::new(),
                next_cursor: None,
            });
        }
        let limit = page_size(filter.limit);
        let limit_text = limit.to_string();
        let mut items: Vec<LiveOrder> = Vec::new();
        for symbol in self.markets_for(filter.product.as_ref()) {
            let mut found = 0;
            for (from, to) in windows(filter.start_ms, filter.end_ms) {
                let start = from.map(|ms| ms.to_string());
                let end = to.map(|ms| ms.to_string());
                let mut query: Vec<(&str, &str)> =
                    vec![("symbol", symbol.as_str()), ("limit", limit_text.as_str())];
                if let Some(start) = &start {
                    query.push(("startTime", start));
                }
                if let Some(end) = &end {
                    query.push(("endTime", end));
                }
                let list: Vec<OrderDto> =
                    decode(self.get("/api/v3/allOrders", &query)?, "the order list")?;
                found += list.len();
                items.extend(list.iter().filter_map(order_from));
                if found >= limit as usize {
                    break;
                }
            }
        }
        if !filter.statuses.is_empty() {
            items.retain(|order| filter.statuses.contains(&order.status));
        }
        items.sort_by(|a, b| {
            b.created_ms
                .cmp(&a.created_ms)
                .then_with(|| b.id.as_str().cmp(a.id.as_str()))
        });
        items.truncate(limit as usize);
        Ok(Page {
            items,
            next_cursor: None,
        })
    }

    /// The account's trades in one market: the latest `limit`, or those `which` narrows it to.
    fn trades(&self, symbol: &str, limit: u32, which: &[(&str, &str)]) -> Result<Vec<TradeDto>> {
        let limit = limit.to_string();
        let mut query = vec![("symbol", symbol), ("limit", limit.as_str())];
        query.extend_from_slice(which);
        decode(self.get("/api/v3/myTrades", &query)?, "the trade list")
    }

    pub(super) fn do_fills(
        &self,
        filter: &FillFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveFill>> {
        if cursor.is_some_and(|c| !c.is_empty()) {
            return Ok(Page {
                items: Vec::new(),
                next_cursor: None,
            });
        }
        let limit = page_size(filter.limit);
        // One order names its own market and number.
        let of_order = filter.order.as_ref().and_then(|id| split_id(id.as_str()));
        let order_number = of_order.map(|(_, number)| number.to_string());
        let symbols = match of_order {
            Some((symbol, _)) => vec![symbol.to_owned()],
            None => self.markets_for(filter.product.as_ref()),
        };
        // `myTrades` takes an order number or a time range, not both: with an order, the range is
        // applied here.
        let ranges = if order_number.is_some() {
            vec![(None, None)]
        } else {
            windows(filter.start_ms, filter.end_ms)
        };
        let mut items: Vec<LiveFill> = Vec::new();
        for symbol in symbols {
            let listing = self.listing(&symbol);
            let (base, quote) = listing.as_ref().map_or((None, None), |l| {
                (Some(l.base.as_str()), Some(l.quote.as_str()))
            });
            let mut found = 0;
            for (from, to) in &ranges {
                let start = from.map(|ms| ms.to_string());
                let end = to.map(|ms| ms.to_string());
                let mut which: Vec<(&str, &str)> = Vec::new();
                if let Some(number) = &order_number {
                    which.push(("orderId", number));
                }
                if let Some(start) = &start {
                    which.push(("startTime", start));
                }
                if let Some(end) = &end {
                    which.push(("endTime", end));
                }
                let list = self.trades(&symbol, limit, &which)?;
                found += list.len();
                items.extend(
                    list.iter()
                        .filter_map(|trade| fill_from(trade, base, quote)),
                );
                if found >= limit as usize {
                    break;
                }
            }
        }
        if order_number.is_some() {
            items.retain(|fill| {
                filter.start_ms.is_none_or(|from| fill.time_ms >= from)
                    && filter.end_ms.is_none_or(|to| fill.time_ms <= to)
            });
        }
        items.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        items.truncate(limit as usize);
        Ok(Page {
            items,
            next_cursor: None,
        })
    }

    /// `myTrades` with `fromId`: the one way Binance gives trades older than a day in order. It
    /// answers from that trade number on, oldest first, with no time range allowed.
    pub(super) fn do_executions_after(
        &self,
        product: &ProductId,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Executions> {
        let symbol = product.as_str();
        let from = match after {
            None => 0,
            // Trade numbers are counted per market: one of another market would silently skip some.
            Some(id) => split_id(id)
                .filter(|(market, _)| *market == symbol)
                .and_then(|(_, number)| number.checked_add(1))
                .ok_or_else(|| {
                    BrokerError::new(ErrorKind::Invalid, "That is not a trade of this market.")
                })?,
        };
        let limit = if limit == 0 {
            MAX_PAGE
        } else {
            page_size(limit)
        };
        let listing = self.listing_or_unlisted(symbol)?;
        let (base, quote) = listing.as_ref().map_or((None, None), |l| {
            (Some(l.base.as_str()), Some(l.quote.as_str()))
        });
        let list = self.trades(symbol, limit, &[("fromId", &from.to_string())])?;
        let more = list.len() >= limit as usize;
        let mut items = list
            .iter()
            .map(|trade| {
                execution_from(trade, base, quote)
                    .zip(trade.id)
                    .filter(|(_, id)| trade.symbol == symbol && *id >= from)
                    .map(|(execution, id)| (id, execution))
                    // Name the row: it stops the history here until someone finds out why.
                    .ok_or_else(|| match trade.id {
                        Some(id) => unreadable(&format!("trade {}", compound_id(symbol, id))),
                        None => unreadable("a trade with no id"),
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        items.sort_by_key(|(id, _)| *id);
        Ok(Executions {
            items: items.into_iter().map(|(_, execution)| execution).collect(),
            more,
        })
    }
}

fn page_size(asked: u32) -> u32 {
    if asked == 0 { DEFAULT_PAGE } else { asked }.clamp(1, MAX_PAGE)
}

/// Binance says a few things on an order that mean it may have acted, whatever the status line.
fn place_failure(error: BrokerError) -> BrokerError {
    let code = error.code.as_deref().unwrap_or_default();
    if error.kind == ErrorKind::Rejected && UNKNOWN_OUTCOME_CODES.contains(&code) {
        return BrokerError {
            kind: ErrorKind::OutcomeUnknown,
            user_text: "Binance could not say what became of the order. It may have been placed."
                .to_owned(),
            ..error
        };
    }
    // The id we chose is already in use: very likely by this very order, sent before.
    if error.kind == ErrorKind::Rejected
        && code == "-2010"
        && error.to_string().to_lowercase().contains("duplicate")
    {
        return BrokerError {
            kind: ErrorKind::OutcomeUnknown,
            user_text: "An order with this id already exists. It is being looked up.".to_owned(),
            ..error
        };
    }
    error
}

#[cfg(test)]
mod estimate_tests {
    use super::*;
    use crate::model::types::{ProductId, StopDirection};

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn rates() -> CommissionRates {
        CommissionRates {
            maker: d("0.001"),
            taker: d("0.002"),
            buyer: d("0"),
            seller: d("0"),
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
        assert_eq!(resting.fees, Some(d("0.2")));
        assert_eq!(resting.total, Some(d("200.2")));
        let crossing = estimate(
            &limit(Side::Buy, "102", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(crossing.fees, Some(d("0.408")), "taker on 204");
        let selling = estimate(
            &limit(Side::Sell, "100", TimeInForce::GoodTilCancelled, false),
            bid,
            ask,
            Some(&rates()),
        );
        assert_eq!(
            selling.total,
            Some(d("199.8")),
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
        assert_eq!(post.fees, Some(d("0.4")));
        let ioc = estimate(
            &limit(Side::Buy, "100", TimeInForce::ImmediateOrCancel, false),
            None,
            None,
            Some(&rates()),
        );
        assert_eq!(ioc.fees, Some(d("0.4")));
    }

    #[test]
    fn nothing_is_guessed_when_a_figure_cannot_be_known() {
        // A resting limit with no book: whether it crosses is not known, so neither is its fee.
        let unknown = estimate(
            &limit(Side::Buy, "100", TimeInForce::GoodTilCancelled, false),
            None,
            None,
            Some(&rates()),
        );
        assert_eq!(unknown.quote, Some(d("200")));
        assert_eq!(unknown.fees, None);
        assert_eq!(unknown.total, None);
        // No commission rates: no fee.
        let no_rates = estimate(
            &limit(Side::Buy, "100", TimeInForce::ImmediateOrCancel, false),
            None,
            None,
            None,
        );
        assert_eq!(no_rates.fees, None);
        // A market order with no price to take has no value.
        let market = OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side: Side::Buy,
            kind: OrderKind::Market {
                size: OrderSize::Base(d("1")),
            },
        };
        let none = estimate(&market, None, None, Some(&rates()));
        assert_eq!(none.quote, None);
        assert_eq!(none.base, Some(d("1")));
    }

    #[test]
    fn a_market_buy_takes_the_ask_and_a_spend_is_turned_into_an_amount() {
        let by_size = OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side: Side::Buy,
            kind: OrderKind::Market {
                size: OrderSize::Base(d("2")),
            },
        };
        let figures = estimate(&by_size, Some(d("99")), Some(d("100")), Some(&rates()));
        assert_eq!(figures.price, Some(d("100")));
        assert_eq!(figures.quote, Some(d("200")));
        assert_eq!(figures.fees, Some(d("0.4")));
        let by_spend = OrderDraft {
            kind: OrderKind::Market {
                size: OrderSize::Quote(d("250")),
            },
            ..by_size
        };
        let figures = estimate(&by_spend, Some(d("99")), Some(d("100")), Some(&rates()));
        assert_eq!(figures.quote, Some(d("250")));
        assert_eq!(figures.base, Some(d("2.5")));
    }

    #[test]
    fn a_stop_is_priced_at_its_limit_and_assumed_to_take() {
        let stop = OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side: Side::Sell,
            kind: OrderKind::StopLimit {
                base_size: d("1"),
                stop_price: d("95"),
                limit_price: d("94"),
                direction: StopDirection::Down,
                tif: TimeInForce::GoodTilCancelled,
            },
        };
        let figures = estimate(&stop, None, None, Some(&rates()));
        assert_eq!(figures.quote, Some(d("94")));
        assert_eq!(figures.fees, Some(d("0.188")));
    }

    #[test]
    fn a_reply_that_may_mean_the_order_was_placed_is_not_a_refusal() {
        for code in ["-1006", "-1007"] {
            let error = place_failure(BrokerError::new(ErrorKind::Rejected, "x").with_code(code));
            assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{code}");
        }
        let duplicate = place_failure(
            BrokerError::new(ErrorKind::Rejected, "Duplicate order sent.").with_code("-2010"),
        );
        assert_eq!(duplicate.kind, ErrorKind::OutcomeUnknown);
        let funds = place_failure(
            BrokerError::new(
                ErrorKind::Rejected,
                "Account has insufficient balance for requested action.",
            )
            .with_code("-2010"),
        );
        assert_eq!(funds.kind, ErrorKind::Rejected, "a clear refusal stays one");
    }
}
