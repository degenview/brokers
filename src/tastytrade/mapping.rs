//! Between this crate's trading vocabulary and tastytrade's: symbols in, order bodies out, orders,
//! fills and market rules back in.
//!
//! **Names.** tastytrade names a US stock or ETF by its ticker, upper case, with a slash for a
//! share class (`AAPL`, `BRK/B`), as dxFeed does. That is this crate's [`ProductId`]; the base
//! asset is the ticker and the quote asset is always `USD`. An order's id is a number.
//! Money is a [`Decimal`] throughout and an order goes out with exactly the digits the user
//! confirmed.

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::wire::{EquityDto, FillDto, LegDto, OrderDto, decimal, text, time_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    OrderType, ProductId, ProductSpec, REPLACED_REASON, Restrictions, Side, StopDirection,
    TimeInForce,
};
use crate::time::parse_rfc3339_ms;

pub const EQUITY: &str = "Equity";
const BUY_TO_OPEN: &str = "Buy to Open";
const SELL_TO_CLOSE: &str = "Sell to Close";

/// A ticker as tastytrade names it, from the ways a chart may spell it: `aapl`, `BRK/B`. Anything
/// else (a currency pair, a future, a crypto pair, an index of another venue) is not read: another
/// spelling is another market.
pub fn symbol_of(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_uppercase();
    let (root, class) = match text.split_once('/') {
        Some((root, class)) => (root, Some(class)),
        None => (text.as_str(), None),
    };
    let plain = |part: &str, longest: usize| {
        !part.is_empty() && part.len() <= longest && part.chars().all(|c| c.is_ascii_uppercase())
    };
    // A share class is a letter or two; three is a currency (`EUR/USD`).
    let fine = plain(root, 6) && class.is_none_or(|class| plain(class, 2));
    fine.then_some(text)
}

/// The ticker as one segment of a request path.
pub fn path_segment(symbol: &str) -> String {
    symbol.replace('/', "%2F")
}

/// Whether `id` is a number, the only shape of a tastytrade order id. Checked before an id goes
/// into a request path.
pub fn is_order_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

/// Ours are UUIDs; anything else printable and short is passed as it is.
pub fn client_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_graphic())
}

/// The direction tastytrade gives a stop: a buy stop triggers when the price rises to it, a sell
/// stop when it falls to it.
pub fn native_direction(side: Side) -> StopDirection {
    match side {
        Side::Buy => StopDirection::Up,
        Side::Sell => StopDirection::Down,
    }
}

pub fn tif_text(tif: TimeInForce) -> Result<&'static str> {
    match tif {
        TimeInForce::Day => Ok("Day"),
        TimeInForce::GoodTilCancelled => Ok("GTC"),
        _ => Err(BrokerError::unsupported(
            "Orders here last the day or until cancelled.",
        )),
    }
}

/// A time in force as tastytrade lists it. `gtc_date` is the last day of a good-till-date order.
fn tif_from(text: &str, gtc_date: Option<&str>) -> Option<TimeInForce> {
    match text {
        "Day" => Some(TimeInForce::Day),
        "GTC" => Some(TimeInForce::GoodTilCancelled),
        "IOC" => Some(TimeInForce::ImmediateOrCancel),
        "GTD" => gtc_date
            .and_then(|date| parse_rfc3339_ms(&format!("{date}T23:59:59Z")))
            .map(TimeInForce::GoodTilDate),
        // Extended-hours orders are placed in tastytrade's own app and only shown here.
        _ => None,
    }
}

/// Which way the money goes: a purchase pays, a sale is paid.
pub fn price_effect(side: Side) -> &'static str {
    match side {
        Side::Buy => "Debit",
        Side::Sell => "Credit",
    }
}

fn whole_shares(size: Decimal) -> Result<Value> {
    use std::str::FromStr;
    let refuse = || BrokerError::invalid("Only whole shares are traded here.");
    if size != size.trunc() || size <= Decimal::ZERO {
        return Err(refuse());
    }
    serde_json::Number::from_str(&size.trunc().normalize().to_string())
        .map(Value::Number)
        .map_err(|_| refuse())
}

/// The body of an order, in tastytrade's words; the dry run takes the same one. `client_id` is the
/// id we chose for the order.
///
/// A sale only closes shares that are held (`Sell to Close` with strict validation): without the
/// flag tastytrade may turn a close with nothing to close into a short sale.
pub fn order_body(draft: &OrderDraft, client_id: &str) -> Result<Value> {
    if symbol_of(draft.product.as_str()).as_deref() != Some(draft.product.as_str()) {
        return Err(BrokerError::unsupported(format!(
            "{} is not a stock or ETF ticker, so it is not traded here.",
            draft.product
        )));
    }
    let size = match &draft.kind {
        OrderKind::Market {
            size: OrderSize::Base(size),
        }
        | OrderKind::Limit {
            base_size: size, ..
        }
        | OrderKind::StopLimit {
            base_size: size, ..
        } => *size,
        OrderKind::Market {
            size: OrderSize::Quote(_),
        } => {
            return Err(BrokerError::unsupported(
                "An order is sized in shares, not in dollars.",
            ));
        }
    };
    let action = match draft.side {
        Side::Buy => BUY_TO_OPEN,
        Side::Sell => SELL_TO_CLOSE,
    };
    let mut body = Map::new();
    body.insert("external-identifier".into(), json!(client_id));
    body.insert(
        "advanced-instructions".into(),
        json!({"strict-position-effect-validation": true}),
    );
    body.insert(
        "legs".into(),
        json!([{
            "instrument-type": EQUITY,
            "symbol": draft.product.as_str(),
            "quantity": whole_shares(size)?,
            "action": action,
        }]),
    );
    let mut priced = |price: Decimal| {
        body.insert("price".into(), json!(price.to_string()));
        body.insert("price-effect".into(), json!(price_effect(draft.side)));
    };
    let (kind, tif) = match &draft.kind {
        OrderKind::Market { .. } => ("Market", "Day"),
        OrderKind::Limit {
            price,
            tif,
            post_only,
            ..
        } => {
            if *post_only {
                return Err(BrokerError::unsupported(
                    "Post-only orders are not available for stocks.",
                ));
            }
            priced(*price);
            ("Limit", tif_text(*tif)?)
        }
        OrderKind::StopLimit {
            stop_price,
            limit_price,
            direction,
            tif,
            ..
        } => {
            if *direction != native_direction(draft.side) {
                return Err(BrokerError::unsupported(
                    "A buy stop triggers when the price rises to it and a sell stop when the price falls to it. A stop on the other side of the market cannot be placed here.",
                ));
            }
            priced(*limit_price);
            body.insert("stop-trigger".into(), json!(stop_price.to_string()));
            ("Stop Limit", tif_text(*tif)?)
        }
    };
    body.insert("order-type".into(), json!(kind));
    body.insert("time-in-force".into(), json!(tif));
    Ok(Value::Object(body))
}

/// What an order's `status` says. One this crate does not know is `Unknown`, which is treated as
/// still working. `replaced` says whether tastytrade names an order that took its place.
pub fn status(text: &str, replaced: bool) -> (OrderStatus, Option<String>) {
    match text {
        "Received" | "Routed" | "In Flight" | "Contingent" => (OrderStatus::Pending, None),
        "Live" => (OrderStatus::Open, None),
        "Cancel Requested" | "Remove Pending" => (OrderStatus::CancelQueued, None),
        "Replace Requested" => (OrderStatus::EditQueued, None),
        "Filled" => (OrderStatus::Filled, None),
        "Cancelled" if replaced => (OrderStatus::Cancelled, Some(REPLACED_REASON.to_owned())),
        "Cancelled" | "Partially Removed" | "Removed" | "Dead" => (OrderStatus::Cancelled, None),
        "Expired" => (OrderStatus::Expired, None),
        "Rejected" => (OrderStatus::Failed, None),
        _ => (OrderStatus::Unknown, None),
    }
}

/// The one leg of a stock order. `None` for anything else: options, futures, crypto and spreads
/// are not shown.
fn equity_leg(dto: &OrderDto) -> Option<&LegDto> {
    match dto.legs.as_slice() {
        [leg] if leg.instrument_type == EQUITY => Some(leg),
        _ => None,
    }
}

fn side_of(action: &str) -> Option<Side> {
    // `Sell to Open` and `Buy to Close` are a short position made in tastytrade's own app.
    if action.starts_with("Buy") {
        Some(Side::Buy)
    } else if action.starts_with("Sell") {
        Some(Side::Sell)
    } else {
        None
    }
}

/// An order of tastytrade's as this crate sees it. `None` when it is not a one-leg stock order or
/// is unreadable.
pub fn order_from(dto: &OrderDto) -> Option<LiveOrder> {
    let id = text(&dto.id).filter(|id| is_order_id(id))?;
    let leg = equity_leg(dto)?;
    let symbol = symbol_of(&leg.symbol)?;
    let side = side_of(&leg.action)?;
    let replaced = text(&dto.replacing_order_id).is_some_and(|other| other != "0");
    let (status, mut reason) = status(&dto.status, replaced);
    if status == OrderStatus::Failed {
        reason = dto.reject_reason.clone().filter(|r| !r.is_empty());
    }
    let order_type = match dto.order_type.as_str() {
        "Market" => OrderType::Market,
        "Limit" => OrderType::Limit,
        "Stop Limit" => OrderType::StopLimit,
        "Stop" => OrderType::StopMarket,
        _ => OrderType::Other,
    };
    let quantity = decimal(&leg.quantity);
    let mut fill_size = Decimal::ZERO;
    let mut fill_value = Decimal::ZERO;
    for fill in &leg.fills {
        if let (Some(size), Some(price)) = (decimal(&fill.quantity), decimal(&fill.fill_price)) {
            fill_size += size;
            fill_value += size * price;
        }
    }
    // An order may be called filled before its fills are listed.
    let done = match (quantity, decimal(&leg.remaining_quantity)) {
        (Some(quantity), _) if status == OrderStatus::Filled => quantity,
        (Some(quantity), Some(remaining)) => (quantity - remaining).max(Decimal::ZERO),
        _ => Decimal::ZERO,
    };
    let filled = fill_size.max(done);
    // tastytrade reports an order that just filled as still `Live`, its fill already listed, a
    // moment before it calls it `Filled`. Nothing is left of it to work, change or cancel.
    let status =
        if status.is_working() && quantity.is_some_and(|q| q > Decimal::ZERO && filled >= q) {
            OrderStatus::Filled
        } else {
            status
        };
    let average = (fill_size > Decimal::ZERO).then(|| (fill_value / fill_size).normalize());
    let limit = matches!(order_type, OrderType::Limit | OrderType::StopLimit);
    let stop = matches!(order_type, OrderType::StopLimit | OrderType::StopMarket);
    Some(LiveOrder {
        id: OrderId::new(id),
        client_id: dto
            .external_identifier
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(ClientOrderId::new),
        product: ProductId::new(symbol),
        side,
        order_type,
        status,
        tif: tif_from(&dto.time_in_force, dto.gtc_date.as_deref()),
        size: quantity
            .map(OrderSize::Base)
            .or_else(|| decimal(&dto.value).map(OrderSize::Quote)),
        limit_price: limit.then(|| decimal(&dto.price)).flatten(),
        stop_price: stop.then(|| decimal(&dto.stop_trigger)).flatten(),
        stop_direction: stop.then(|| native_direction(side)),
        post_only: false,
        filled_size: filled,
        filled_value: average.map_or(Decimal::ZERO, |price| filled * price),
        average_price: average,
        // An order states no fee; stocks are commission-free and the small regulatory fees are
        // booked as transactions.
        fees: Decimal::ZERO,
        created_ms: time_ms(&dto.received_at),
        updated_ms: time_ms(&dto.updated_at),
        reason,
        stop_triggered: false,
    })
}

/// The executions listed on an order.
pub fn fills_from(dto: &OrderDto) -> Vec<LiveFill> {
    let Some(order) = order_from(dto) else {
        return Vec::new();
    };
    let Some(leg) = equity_leg(dto) else {
        return Vec::new();
    };
    let fill = |fill: &FillDto| {
        Some(LiveFill {
            // A fill id is only known to be unique within its order.
            id: format!("{}-{}", order.id, text(&fill.fill_id)?),
            order_id: order.id.clone(),
            product: order.product.clone(),
            side: order.side,
            price: decimal(&fill.fill_price).filter(|p| *p > Decimal::ZERO)?,
            size: decimal(&fill.quantity).filter(|s| *s > Decimal::ZERO)?,
            fee: Decimal::ZERO,
            liquidity: None,
            time_ms: time_ms(&fill.filled_at)?,
        })
    };
    leg.fills.iter().filter_map(fill).collect()
}

/// A stock's rules: whole shares, and the tick tastytrade states for prices from a dollar up.
pub fn spec_from(dto: &EquityDto, now_ms: i64) -> Option<ProductSpec> {
    let symbol = symbol_of(&dto.symbol)?;
    if dto.is_index {
        return None;
    }
    // The entry without a threshold is the tick above the highest threshold.
    let tick = dto
        .tick_sizes
        .iter()
        .find(|tick| decimal(&tick.threshold).is_none())
        .and_then(|tick| decimal(&tick.value))
        .filter(|tick| *tick > Decimal::ZERO)
        .unwrap_or_else(|| Decimal::new(1, 2));
    let name = dto
        .short_description
        .as_deref()
        .or(dto.description.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&symbol)
        .to_owned();
    Some(ProductSpec {
        id: ProductId::new(symbol.clone()),
        base: symbol,
        quote: "USD".to_owned(),
        display_name: name,
        price_increment: tick,
        base_increment: Decimal::ONE,
        base_min: Decimal::ONE,
        base_max: None,
        quote_increment: Decimal::new(1, 2),
        quote_min: Decimal::ZERO,
        quote_max: None,
        restrictions: Restrictions {
            offline: dto.active == Some(false),
            trading_disabled: dto.halted_at.as_deref().is_some_and(|at| !at.is_empty()),
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn draft(side: Side, kind: OrderKind) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("AAPL"),
            side,
            kind,
        }
    }

    fn limit(size: &str, price: &str) -> OrderKind {
        OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        }
    }

    #[test]
    fn tickers_are_read_and_other_markets_are_not() {
        assert_eq!(symbol_of("aapl").as_deref(), Some("AAPL"));
        assert_eq!(symbol_of(" BRK/B ").as_deref(), Some("BRK/B"));
        assert_eq!(path_segment("BRK/B"), "BRK%2FB");
        for bad in [
            "",
            "EUR/USD",
            "BTC/USD:CXDXF",
            "/ES:XCME",
            "HSI:HK",
            "$DJI",
            "AAPL/",
            "A/B/C",
            "../X",
            "TOOLONGNAME",
        ] {
            assert_eq!(symbol_of(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_purchase_opens_and_pays_and_a_sale_only_closes() {
        let buy = order_body(&draft(Side::Buy, limit("10", "150.10")), "c1").unwrap();
        assert_eq!(
            buy,
            json!({
                "order-type": "Limit", "time-in-force": "GTC", "price": "150.10",
                "price-effect": "Debit", "external-identifier": "c1",
                "advanced-instructions": {"strict-position-effect-validation": true},
                "legs": [{"instrument-type": "Equity", "symbol": "AAPL", "quantity": 10,
                    "action": "Buy to Open"}],
            })
        );
        let sell = order_body(&draft(Side::Sell, limit("2.0", "1")), "c").unwrap();
        assert_eq!(sell["price-effect"], "Credit");
        assert_eq!(sell["legs"][0]["action"], "Sell to Close");
        assert_eq!(sell["legs"][0]["quantity"], 2);
    }

    #[test]
    fn a_market_order_has_no_price_and_a_stop_limit_has_both() {
        let market = order_body(
            &draft(
                Side::Buy,
                OrderKind::Market {
                    size: OrderSize::Base(d("3")),
                },
            ),
            "c",
        )
        .unwrap();
        assert_eq!(market["order-type"], "Market");
        assert_eq!(market["time-in-force"], "Day");
        assert!(market.get("price").is_none() && market.get("price-effect").is_none());
        let stop = |side, direction| {
            order_body(
                &draft(
                    side,
                    OrderKind::StopLimit {
                        base_size: d("1"),
                        stop_price: d("140"),
                        limit_price: d("139.50"),
                        direction,
                        tif: TimeInForce::Day,
                    },
                ),
                "c",
            )
        };
        let sell = stop(Side::Sell, StopDirection::Down).unwrap();
        assert_eq!(sell["order-type"], "Stop Limit");
        assert_eq!(sell["stop-trigger"], "140");
        assert_eq!(sell["price"], "139.50");
        assert!(stop(Side::Sell, StopDirection::Up).is_err());
        assert!(stop(Side::Buy, StopDirection::Down).is_err());
    }

    #[test]
    fn what_cannot_be_placed_is_refused_before_it_is_sent() {
        for kind in [
            limit("0.5", "1"),
            OrderKind::Market {
                size: OrderSize::Quote(d("25")),
            },
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::FillOrKill,
                post_only: false,
            },
        ] {
            assert!(order_body(&draft(Side::Buy, kind), "c").is_err());
        }
    }

    fn order(json: Value) -> Option<LiveOrder> {
        order_from(&serde_json::from_value(json).unwrap())
    }

    #[test]
    fn an_order_is_read_with_its_prices_and_fills() {
        let read = order(json!({
            "id": 54_321, "status": "Live", "order-type": "Limit", "time-in-force": "GTC",
            "price": "150.50", "price-effect": "Debit", "external-identifier": "c-1",
            "received-at": "2025-04-29T21:33:25.535Z", "updated-at": 1_745_962_406_000_i64,
            "legs": [{"instrument-type": "Equity", "symbol": "AAPL", "action": "Buy to Open",
                "quantity": "10", "remaining-quantity": "6",
                "fills": [{"fill-id": "1", "quantity": "1", "fill-price": "150.00",
                    "filled-at": "2025-04-29T21:34:00Z"},
                    {"fill-id": "2", "quantity": "3", "fill-price": "150.40",
                    "filled-at": "2025-04-29T21:35:00Z"}]}]
        }))
        .unwrap();
        assert_eq!(read.id.as_str(), "54321");
        assert_eq!(read.status, OrderStatus::Open);
        assert_eq!(read.size, Some(OrderSize::Base(d("10"))));
        assert_eq!(read.filled_size, d("4"));
        assert_eq!(read.average_price, Some(d("150.30")));
        assert_eq!(read.filled_value, d("601.20"));
        assert_eq!(read.limit_price, Some(d("150.50")));
        assert_eq!(read.updated_ms, Some(1_745_962_406_000));
        assert_eq!(read.created_ms, Some(1_745_962_405_535));
    }

    #[test]
    fn a_working_order_with_nothing_left_is_already_filled() {
        let at = |status: &str, remaining: u32| {
            let fills = if remaining == 0 {
                json!([{"fill-id": "1", "quantity": 1, "fill-price": "10.505"}])
            } else {
                json!([])
            };
            order(
                json!({"id": 1, "status": status, "order-type": "Limit", "price": "10.51",
                "legs": [{"instrument-type": "Equity", "symbol": "NOK", "action": "Buy to Open",
                    "quantity": 1, "remaining-quantity": remaining, "fills": fills}]}),
            )
            .unwrap()
            .status
        };
        // The order tastytrade sends them in: routed, then live with the fill on it, then filled.
        assert_eq!(at("Routed", 1), OrderStatus::Pending);
        assert_eq!(at("Live", 0), OrderStatus::Filled);
        assert_eq!(at("Filled", 0), OrderStatus::Filled);
        assert_eq!(at("Live", 1), OrderStatus::Open);
        assert_eq!(at("Cancel Requested", 0), OrderStatus::Filled);
    }

    #[test]
    fn options_and_spreads_are_left_out_and_a_replaced_order_says_so() {
        let leg = json!({"instrument-type": "Equity", "symbol": "AAPL", "action": "Sell to Close",
            "quantity": "1"});
        let option = json!({"instrument-type": "Equity Option", "symbol": "AAPL  250620C00200000",
            "action": "Buy to Open", "quantity": "1"});
        for legs in [json!([option]), json!([leg, leg]), json!([])] {
            assert!(order(json!({"id": 1, "status": "Live", "legs": legs})).is_none());
        }
        let replaced = order(
            json!({"id": 1, "status": "Cancelled", "order-type": "Limit",
            "replacing-order-id": "2", "legs": [leg]}),
        )
        .unwrap();
        assert!(replaced.was_replaced());
        assert!(order(json!({"id": "../x", "status": "Live", "legs": [leg]})).is_none());
    }

    #[test]
    fn statuses_are_told_apart_and_the_unknown_ones_stay_working() {
        use OrderStatus as S;
        for (text, expected) in [
            ("Received", S::Pending),
            ("Routed", S::Pending),
            ("In Flight", S::Pending),
            ("Contingent", S::Pending),
            ("Live", S::Open),
            ("Cancel Requested", S::CancelQueued),
            ("Replace Requested", S::EditQueued),
            ("Filled", S::Filled),
            ("Cancelled", S::Cancelled),
            ("Expired", S::Expired),
            ("Rejected", S::Failed),
            ("Removed", S::Cancelled),
            ("Partially Removed", S::Cancelled),
            ("Something New", S::Unknown),
        ] {
            assert_eq!(status(text, false).0, expected, "{text}");
        }
    }

    #[test]
    fn a_stocks_rules_come_with_its_tick_and_an_index_is_not_one() {
        let spec = |json: Value| spec_from(&serde_json::from_value(json).unwrap(), 5);
        let apple = spec(
            json!({"symbol": "AAPL", "description": "Apple Inc.", "active": true,
            "tick-sizes": [{"value": "0.0001", "threshold": "1.0"}, {"value": "0.01"}]}),
        )
        .unwrap();
        assert_eq!(apple.price_increment, d("0.01"));
        assert_eq!(apple.base_increment, Decimal::ONE);
        assert_eq!(apple.display_name, "Apple Inc.");
        assert_eq!(apple.restrictions.blocked_reason(), None);
        assert!(spec(json!({"symbol": "SPX", "is-index": true})).is_none());
        let gone = spec(json!({"symbol": "OLD", "active": false})).unwrap();
        assert!(gone.restrictions.blocked_reason().is_some());
    }
}
