//! Between this crate's trading vocabulary and Bitget's: order bodies out, orders, fills and market
//! rules in. Money is a [`Decimal`] throughout and an order goes out with exactly the digits the
//! user confirmed.

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use super::wire::{FillDto, InstrumentDto, OrderDto, parse_decimal, parse_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, TimeInForce,
};

/// The only product category this adapter trades.
pub const CATEGORY: &str = "SPOT";

/// Bitget names a spot market with no separator: `BTCUSDT`. `btc-usdt` and `BTC/USDT` are the same
/// market; anything else (a perpetual's `.P`, a bare coin) is not one.
pub fn symbol_of(text: &str) -> Option<String> {
    let upper: String = text
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| !matches!(c, '/' | '-'))
        .collect();
    (upper.len() >= 4 && upper.chars().all(|c| c.is_ascii_alphanumeric())).then_some(upper)
}

/// Whether `id` is a dashed UUID (`8-4-4-4-12` hex digits).
fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.chars().enumerate().all(|(index, c)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit() && !c.is_ascii_uppercase()
            }
        })
}

fn is_bare_uuid(id: &str) -> bool {
    id.len() == 32
        && id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// The `clientOid` Bitget is sent for our id. Bitget takes 1 to 32 characters, so the dashed UUIDs
/// this crate makes go out without their dashes and [`display_client_id`] puts them back. Any other
/// id goes out as it is when Bitget takes it; one that would not come back the same is refused.
pub fn wire_client_id(id: &str) -> Option<String> {
    if is_uuid(id) {
        return Some(id.replace('-', ""));
    }
    let takes = !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '/' | '_' | '-'));
    (takes && !is_bare_uuid(id)).then(|| id.to_owned())
}

/// Our id for a `clientOid` read from Bitget (see [`wire_client_id`]).
pub fn display_client_id(wire: &str) -> String {
    if is_bare_uuid(wire) {
        format!(
            "{}-{}-{}-{}-{}",
            &wire[0..8],
            &wire[8..12],
            &wire[12..16],
            &wire[16..20],
            &wire[20..32]
        )
    } else {
        wire.to_owned()
    }
}

pub fn side_from(text: &str) -> Option<Side> {
    match text.trim().to_ascii_lowercase().as_str() {
        "buy" => Some(Side::Buy),
        "sell" => Some(Side::Sell),
        _ => None,
    }
}

fn tif_text(tif: TimeInForce) -> Result<&'static str> {
    match tif {
        TimeInForce::GoodTilCancelled => Ok("gtc"),
        TimeInForce::ImmediateOrCancel => Ok("ioc"),
        TimeInForce::FillOrKill => Ok("fok"),
        TimeInForce::GoodTilDate(_) => Err(BrokerError::unsupported(
            "Bitget has no good-till-date orders.",
        )),
        TimeInForce::Day => Err(BrokerError::unsupported(
            "Bitget has no day orders: they last until cancelled.",
        )),
    }
}

/// The body of an order, in Bitget's words. `client_id` is the `clientOid` to send (already in
/// Bitget's alphabet, see [`wire_client_id`]).
///
/// Bitget reads `qty` of a market buy as an amount of the **quote** asset to spend, and of every
/// other order as a quantity of the asset.
pub fn order_body(draft: &OrderDraft, client_id: Option<&str>) -> Result<Value> {
    let mut body = Map::new();
    let mut set = |name: &str, value: String| {
        body.insert(name.to_owned(), Value::String(value));
    };
    set("category", CATEGORY.to_owned());
    set("symbol", draft.product.as_str().to_owned());
    set(
        "side",
        match draft.side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        }
        .to_owned(),
    );
    match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            set("orderType", "market".to_owned());
            match (draft.side, size) {
                (Side::Buy, OrderSize::Quote(amount)) => set("qty", amount.to_string()),
                (Side::Sell, OrderSize::Base(quantity)) => set("qty", quantity.to_string()),
                (Side::Buy, OrderSize::Base(_)) => {
                    return Err(BrokerError::unsupported(
                        "A Bitget market buy is placed as an amount to spend, not as a quantity of the asset. Enter the amount to spend, or use a limit order.",
                    ));
                }
                (Side::Sell, OrderSize::Quote(_)) => {
                    return Err(BrokerError::unsupported(
                        "A market sell is sized in the asset you are selling.",
                    ));
                }
            }
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            let tif_word = if *post_only {
                // A post-only order is a time in force of its own at Bitget.
                if *tif != TimeInForce::GoodTilCancelled {
                    return Err(BrokerError::invalid(
                        "A post-only order stays until cancelled; it cannot be immediate-or-cancel or fill-or-kill.",
                    ));
                }
                "post_only"
            } else {
                tif_text(*tif)?
            };
            set("orderType", "limit".to_owned());
            set("qty", base_size.to_string());
            set("price", price.to_string());
            set("timeInForce", tif_word.to_owned());
        }
        OrderKind::StopLimit { .. } => {
            return Err(BrokerError::unsupported(
                "Stop-limit orders are not placed from here: Bitget's strategy orders work differently and have not been checked.",
            ));
        }
    }
    if let Some(client_id) = client_id {
        set("clientOid", client_id.to_owned());
    }
    Ok(Value::Object(body))
}

pub fn status(text: &str) -> OrderStatus {
    match text.trim().to_ascii_lowercase().as_str() {
        "live" | "new" | "partially_filled" => OrderStatus::Open,
        "filled" => OrderStatus::Filled,
        "cancelled" | "canceled" => OrderStatus::Cancelled,
        _ => OrderStatus::Unknown,
    }
}

/// Why an order ended, when it was not the user who ended it.
fn reason(cancel_reason: &str) -> Option<String> {
    let text = match cancel_reason {
        "fok_not_full_cancel" => "A fill-or-kill order that could not fill whole.",
        "ioc_not_full_cancel" => "The part of an immediate-or-cancel order that did not fill.",
        "post_only_fill_cancel" => "A post-only order that would have filled at once.",
        "self_trade_cancel" | "stp_cancel" => "It would have traded with one of your own orders.",
        _ => return None,
    };
    Some(text.to_owned())
}

/// An order, or `None` when it is not a readable spot order.
pub fn live_order(dto: &OrderDto) -> Option<LiveOrder> {
    let spot = dto.category.is_empty() || dto.category.eq_ignore_ascii_case(CATEGORY);
    if !spot || dto.symbol.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    let side = side_from(&dto.side)?;
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let order_type = match dto.order_type.to_ascii_lowercase().as_str() {
        "market" => OrderType::Market,
        "limit" => OrderType::Limit,
        _ => OrderType::Other,
    };
    let size = match (order_type, side) {
        // What a market buy asked for is an amount of the quote asset.
        (OrderType::Market, Side::Buy) => positive(&dto.amount)
            .or_else(|| positive(&dto.qty))
            .map(OrderSize::Quote),
        _ => positive(&dto.qty).map(OrderSize::Base),
    };
    let not_negative = |text: &str| {
        parse_decimal(text)
            .filter(|v| *v >= Decimal::ZERO)
            .unwrap_or(Decimal::ZERO)
    };
    let filled_size = not_negative(&dto.cum_exec_qty);
    let filled_value = not_negative(&dto.cum_exec_value);
    let tif = match dto.time_in_force.to_ascii_lowercase().as_str() {
        "gtc" | "post_only" => Some(TimeInForce::GoodTilCancelled),
        "ioc" => Some(TimeInForce::ImmediateOrCancel),
        "fok" => Some(TimeInForce::FillOrKill),
        _ => None,
    };
    let created = parse_ms(&dto.created_time);
    let updated = parse_ms(&dto.updated_time);
    Some(LiveOrder {
        id: OrderId::new(&dto.order_id),
        client_id: (!dto.client_oid.is_empty())
            .then(|| ClientOrderId::new(display_client_id(&dto.client_oid))),
        product: ProductId::new(&dto.symbol),
        side,
        order_type,
        status: status(&dto.order_status),
        tif,
        size,
        limit_price: match order_type {
            OrderType::Limit => positive(&dto.price),
            _ => None,
        },
        stop_price: None,
        stop_direction: None,
        post_only: dto.time_in_force.eq_ignore_ascii_case("post_only"),
        filled_size,
        filled_value,
        average_price: positive(&dto.avg_price).or_else(|| {
            (filled_size > Decimal::ZERO)
                .then(|| filled_value.checked_div(filled_size))
                .flatten()
                .filter(|price| *price > Decimal::ZERO)
        }),
        // Fees are stated per fill, in the asset they were paid in; the fills are the source.
        fees: Decimal::ZERO,
        created_ms: (created > 0).then_some(created),
        updated_ms: [updated, created].into_iter().find(|ms| *ms > 0),
        reason: reason(&dto.cancel_reason),
        acts_on: Default::default(),
        stop_triggered: false,
    })
}

/// One fill. The fee is in the quote asset: a fee paid in the base asset is converted at the fill's
/// price, and one paid in a third asset (such as BGB) is **not** converted and shows as zero,
/// because no price for that asset is known here. A fee written as a negative number is what was
/// paid.
pub fn fill_from(dto: &FillDto, base: Option<&str>, quote: Option<&str>) -> Option<LiveFill> {
    if dto.symbol.is_empty() || dto.exec_id.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    let price = parse_decimal(&dto.exec_price)?;
    let size = parse_decimal(&dto.exec_qty)?;
    let fee = dto
        .fee_detail
        .iter()
        .map(|detail| {
            let paid = parse_decimal(&detail.fee).unwrap_or(Decimal::ZERO).abs();
            let coin = Some(detail.fee_coin.as_str()).filter(|coin| !coin.is_empty());
            if coin.is_some() && coin == quote {
                paid
            } else if coin.is_some() && coin == base {
                paid.checked_mul(price).unwrap_or(Decimal::ZERO)
            } else {
                Decimal::ZERO
            }
        })
        .sum();
    Some(LiveFill {
        id: dto.exec_id.clone(),
        order_id: OrderId::new(&dto.order_id),
        product: ProductId::new(&dto.symbol),
        side: side_from(&dto.side)?,
        price,
        size,
        fee,
        liquidity: match dto.trade_scope.to_ascii_lowercase().as_str() {
            "maker" => Some(Liquidity::Maker),
            "taker" => Some(Liquidity::Taker),
            _ => None,
        },
        time_ms: parse_ms(&dto.created_time),
        cause: Default::default(),
    })
}

/// What the connection needs to know about a market that [`ProductSpec`] does not carry.
#[derive(Clone, Debug)]
pub struct Listing {
    pub base: String,
    pub quote: String,
}

/// The step of a number of decimal places: `2` is `0.01`.
fn step(places: &str) -> Option<Decimal> {
    let places: u32 = places.parse().ok().filter(|places| *places <= 18)?;
    Some(Decimal::new(1, places))
}

/// The market's rules, or `None` when Bitget did not state all of them or the market is one this
/// adapter cannot order (a tokenized asset). A missing rule is not read as "no limit".
pub fn spec_from(dto: &InstrumentDto, now_ms: i64) -> Option<(ProductSpec, Listing)> {
    let (base, quote) = (dto.base_coin.as_str(), dto.quote_coin.as_str());
    if base.is_empty()
        || quote.is_empty()
        || symbol_of(&dto.symbol).as_deref() != Some(dto.symbol.as_str())
        || dto.is_reality.eq_ignore_ascii_case("yes")
    {
        return None;
    }
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let not_negative = |text: &str| parse_decimal(text).filter(|v| *v >= Decimal::ZERO);
    let price_increment = step(&dto.price_precision)?;
    let base_increment = step(&dto.quantity_precision)?;
    let quote_increment = step(&dto.quote_precision)?;
    let status = dto.status.to_ascii_lowercase();
    let spec = ProductSpec {
        id: ProductId::new(&dto.symbol),
        base: base.to_owned(),
        quote: quote.to_owned(),
        display_name: format!("{base}/{quote}"),
        price_increment,
        price_figures: None,
        base_increment,
        quote_increment,
        base_min: not_negative(&dto.min_order_qty)?,
        base_max: positive(&dto.max_order_qty),
        quote_min: not_negative(&dto.min_order_amount)?,
        quote_max: positive(&dto.max_market_order_amount),
        restrictions: Restrictions {
            offline: !matches!(status.as_str(), "online" | "limit_open" | "restrictedapi"),
            limit_only: status == "limit_open",
            trading_disabled: status == "restrictedapi",
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    };
    let listing = Listing {
        base: base.to_owned(),
        quote: quote.to_owned(),
    };
    Some((spec, listing))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn draft(kind: OrderKind, side: Side) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn order(json: serde_json::Value) -> LiveOrder {
        live_order(&serde_json::from_value(json).unwrap()).unwrap()
    }

    #[test]
    fn a_dashed_uuid_travels_without_dashes_and_comes_back_whole() {
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let wire = wire_client_id(id).unwrap();
        assert_eq!(wire, "0f8fad5bd9cb469fa16570867728950e");
        assert_eq!(display_client_id(&wire), id);
        assert_eq!(wire_client_id("order_1").as_deref(), Some("order_1"));
        assert_eq!(display_client_id("order_1"), "order_1");
        for bad in [
            "",
            "has space",
            &"x".repeat(33),
            "0f8fad5bd9cb469fa16570867728950e",
        ] {
            assert_eq!(wire_client_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn order_bodies_keep_the_confirmed_digits_and_size_a_market_buy_by_amount() {
        let limit = OrderKind::Limit {
            base_size: d("0.00100"),
            price: d("90000.10"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: true,
        };
        assert_eq!(
            order_body(&draft(limit, Side::Buy), Some("abc")).unwrap(),
            serde_json::json!({"category": "SPOT", "symbol": "BTCUSDT", "side": "buy",
                "orderType": "limit", "qty": "0.00100", "price": "90000.10",
                "timeInForce": "post_only", "clientOid": "abc"})
        );
        let spend = OrderKind::Market {
            size: OrderSize::Quote(d("250")),
        };
        assert_eq!(
            order_body(&draft(spend.clone(), Side::Buy), None).unwrap(),
            serde_json::json!({"category": "SPOT", "symbol": "BTCUSDT", "side": "buy",
                "orderType": "market", "qty": "250"})
        );
        assert!(order_body(&draft(spend, Side::Sell), None).is_err());
        let base = OrderKind::Market {
            size: OrderSize::Base(d("1")),
        };
        assert!(order_body(&draft(base, Side::Buy), None).is_err());
    }

    #[test]
    fn an_order_is_read_and_only_spot_ones() {
        let read = order(
            serde_json::json!({"orderId": "1", "symbol": "BTCUSDT", "side": "buy",
            "orderType": "market", "amount": "250", "qty": "0", "orderStatus": "partially_filled",
            "cumExecQty": "0.001", "cumExecValue": "90", "createdTime": "5"}),
        );
        assert_eq!(read.size, Some(OrderSize::Quote(d("250"))));
        assert_eq!(read.status, OrderStatus::Open);
        assert_eq!(read.average_price, Some(d("90000")));
        assert_eq!((read.created_ms, read.updated_ms), (Some(5), Some(5)));
        let futures: OrderDto = serde_json::from_value(serde_json::json!({"orderId": "2",
            "category": "USDT-FUTURES", "symbol": "BTCUSDT", "side": "buy"}))
        .unwrap();
        assert!(live_order(&futures).is_none());
    }

    #[test]
    fn a_fee_is_given_in_the_quote_asset() {
        let dto: FillDto = serde_json::from_value(serde_json::json!({"execId": "9",
            "orderId": "1", "symbol": "BTCUSDT", "side": "sell", "execPrice": "100",
            "execQty": "2", "tradeScope": "maker", "createdTime": "7",
            "feeDetail": [{"feeCoin": "USDT", "fee": "-0.2"}, {"feeCoin": "BTC", "fee": "0.001"},
                {"feeCoin": "BGB", "fee": "1"}]}))
        .unwrap();
        let fill = fill_from(&dto, Some("BTC"), Some("USDT")).unwrap();
        assert_eq!(fill.fee, d("0.3"));
        assert_eq!(fill.liquidity, Some(Liquidity::Maker));
    }

    #[test]
    fn a_markets_steps_come_from_its_precisions() {
        let row = serde_json::json!({"symbol": "BTCUSDT", "category": "SPOT", "baseCoin": "BTC",
            "quoteCoin": "USDT", "minOrderQty": "0", "maxOrderQty": "0", "pricePrecision": "2",
            "quantityPrecision": "6", "quotePrecision": "8", "minOrderAmount": "1",
            "maxMarketOrderAmount": "1000000", "status": "online", "isReality": "no"});
        let dto: InstrumentDto = serde_json::from_value(row).unwrap();
        let (spec, listing) = spec_from(&dto, 3).unwrap();
        assert_eq!(spec.price_increment, d("0.01"));
        assert_eq!(spec.base_increment, d("0.000001"));
        assert_eq!(spec.quote_min, d("1"));
        assert_eq!((spec.base_max, spec.quote_max), (None, Some(d("1000000"))));
        assert_eq!(listing.base, "BTC");
        assert!(spec.restrictions.blocked_reason().is_none());
    }
}
