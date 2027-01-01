//! Between Fusion's shapes and the neutral model. Pure.

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::wire::{OrderDto, PairDto, TradeDto, decimal};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType,
    ProductId, ProductSpec, Restrictions, Side, StopDirection, TimeInForce,
};
use crate::time::parse_rfc3339_ms;

/// `BTC-EUR` for `BTC-EUR` or `btc/eur`; `None` for anything that does not say where the base
/// ends, so no pair is ever guessed.
pub fn pair_of(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_uppercase().replace('/', "-");
    let (base, quote) = text.split_once('-')?;
    let plain = |asset: &str| !asset.is_empty() && asset.bytes().all(|b| b.is_ascii_alphanumeric());
    (plain(base) && plain(quote)).then(|| format!("{base}-{quote}"))
}

/// A market's rules. A limit Fusion states as `null` does not apply.
pub fn spec_from(pair: &PairDto, now_ms: i64) -> Option<ProductSpec> {
    let id = pair_of(&pair.pair)?;
    let size_increment = positive(&pair.size_increment).unwrap_or(Decimal::ZERO);
    Some(ProductSpec {
        id: ProductId::new(&id),
        base: pair.base_asset.to_ascii_uppercase(),
        quote: pair.quote_asset.to_ascii_uppercase(),
        display_name: id,
        price_increment: positive(&pair.tick_size).unwrap_or(Decimal::ZERO),
        price_figures: None,
        base_increment: size_increment,
        quote_increment: positive(&pair.amount_increment).unwrap_or(Decimal::ZERO),
        // The smallest size is one step; the smallest order is stated as money.
        base_min: size_increment,
        base_max: positive(&pair.max_order_size),
        quote_min: positive(&pair.min_order_amount).unwrap_or(Decimal::ZERO),
        quote_max: positive(&pair.max_order_amount),
        // Only active pairs are listed.
        restrictions: Restrictions::default(),
        fetched_ms: now_ms,
    })
}

fn positive(value: &Value) -> Option<Decimal> {
    decimal(value).filter(|amount| *amount > Decimal::ZERO)
}

fn side_of(text: &str) -> Option<Side> {
    match text {
        "Buy" => Some(Side::Buy),
        "Sell" => Some(Side::Sell),
        _ => None,
    }
}

pub fn side_name(side: Side) -> &'static str {
    match side {
        Side::Buy => "Buy",
        Side::Sell => "Sell",
    }
}

fn status_of(status: &str) -> OrderStatus {
    match status {
        "new" | "partially-filled" => OrderStatus::Open,
        "filled" => OrderStatus::Filled,
        // Partly filled, then cancelled or lapsed: what filled stays in `filled_size`.
        "canceled" | "filled-and-canceled" => OrderStatus::Cancelled,
        "done-for-day" => OrderStatus::Expired,
        "rejected" => OrderStatus::Failed,
        _ => OrderStatus::Unknown,
    }
}

/// The size an order was asked in: quantity in the base asset, or amount in the quote asset
/// (`pricedIn` says which; the other figure is Fusion's estimate).
pub fn size_of(order: &OrderDto) -> Option<OrderSize> {
    let quote = order.pair.split_once('-').map(|(_, quote)| quote);
    if order.priced_in.as_deref().is_some() && order.priced_in.as_deref() == quote {
        positive(&order.amount).map(OrderSize::Quote)
    } else {
        positive(&order.quantity).map(OrderSize::Base)
    }
}

/// An order as the neutral model has it, or `None` for one whose side cannot be read (showing it
/// as a buy or a sell would be a guess).
pub fn order_from(order: &OrderDto) -> Option<LiveOrder> {
    let side = side_of(&order.side)?;
    let order_type = match order.kind.as_str() {
        "Market" => OrderType::Market,
        "Limit" => OrderType::Limit,
        "StopLimit" => OrderType::StopLimit,
        // A stop-market, which can be shown and cancelled but not created here.
        _ => OrderType::Other,
    };
    let stop_price = positive(&order.trigger_price);
    // Fusion has no direction to choose: a buy stop triggers on the way up, a sell stop on the
    // way down.
    let stop_direction = stop_price.map(|_| match side {
        Side::Buy => StopDirection::Up,
        Side::Sell => StopDirection::Down,
    });
    let time = |text: &Option<String>| text.as_deref().and_then(parse_rfc3339_ms);
    let tif = match order.time_in_force.as_deref() {
        Some("GTC") => Some(TimeInForce::GoodTilCancelled),
        Some("GTD") => time(&order.end_time).map(TimeInForce::GoodTilDate),
        Some("IOC") => Some(TimeInForce::ImmediateOrCancel),
        Some("FOK") => Some(TimeInForce::FillOrKill),
        _ => None,
    };
    Some(LiveOrder {
        id: OrderId::new(&order.id),
        client_id: None,
        product: ProductId::new(&order.pair),
        side,
        order_type,
        status: status_of(&order.status),
        tif,
        size: size_of(order),
        limit_price: positive(&order.limit_price),
        stop_price,
        stop_direction,
        post_only: false,
        filled_size: decimal(&order.filled_quantity).unwrap_or(Decimal::ZERO),
        filled_value: decimal(&order.filled_amount).unwrap_or(Decimal::ZERO),
        average_price: positive(&order.filled_average_price),
        fees: order
            .fee
            .as_ref()
            .and_then(|fee| decimal(&fee.amount))
            .unwrap_or(Decimal::ZERO),
        created_ms: time(&order.created_at),
        updated_ms: time(&order.updated_at),
        reason: None,
        acts_on: Default::default(),
        stop_triggered: false,
    })
}

pub fn fill_from(trade: &TradeDto) -> Option<LiveFill> {
    Some(LiveFill {
        id: trade.id.clone(),
        order_id: OrderId::new(&trade.order_id),
        product: ProductId::new(&trade.pair),
        side: side_of(&trade.side)?,
        price: decimal(&trade.price)?,
        size: decimal(&trade.quantity).or_else(|| decimal(&trade.amount))?,
        fee: trade
            .fee
            .as_ref()
            .and_then(|fee| decimal(&fee.amount))
            .unwrap_or(Decimal::ZERO),
        liquidity: None,
        time_ms: trade.executed_at.as_deref().and_then(parse_rfc3339_ms)?,
        cause: Default::default(),
    })
}

/// The body that places `draft`. What Fusion cannot express is refused, never approximated.
pub fn order_body(draft: &OrderDraft) -> Result<Value> {
    let mut body = json!({
        "pair": draft.product.as_str(),
        "side": side_name(draft.side),
    });
    let text = |value: Decimal| Value::String(value.normalize().to_string());
    let good_til_cancelled = |tif: TimeInForce| match tif {
        TimeInForce::GoodTilCancelled => Ok(Value::from("GTC")),
        _ => Err(BrokerError::unsupported(
            "Orders here stay open until cancelled.",
        )),
    };
    match draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            body["type"] = "Market".into();
            match size {
                OrderSize::Base(size) => body["quantity"] = text(size),
                OrderSize::Quote(amount) => body["amount"] = text(amount),
            }
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            if post_only {
                return Err(BrokerError::unsupported("Post-only is not available here."));
            }
            body["type"] = "Limit".into();
            body["quantity"] = text(base_size);
            body["limitPrice"] = text(price);
            body["timeInForce"] = good_til_cancelled(tif)?;
        }
        OrderKind::StopLimit {
            base_size,
            stop_price,
            limit_price,
            direction,
            tif,
        } => {
            let only = match draft.side {
                Side::Buy => StopDirection::Up,
                Side::Sell => StopDirection::Down,
            };
            if direction != only {
                return Err(BrokerError::unsupported(
                    "Here a buy stop must be above the price and a sell stop below it.",
                ));
            }
            body["type"] = "StopLimit".into();
            body["quantity"] = text(base_size);
            body["limitPrice"] = text(limit_price);
            body["triggerPrice"] = text(stop_price);
            body["timeInForce"] = good_til_cancelled(tif)?;
        }
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trade_is_read_under_either_name_of_its_size() {
        for name in ["amount", "quantity"] {
            let mut row = json!({
                "id": "t", "orderId": "o", "pair": "BTC-EUR", "side": "Sell",
                "price": "50000", "executedAt": "2026-09-11T12:15:30.000Z",
            });
            row[name] = "0.15".into();
            let trade: TradeDto = serde_json::from_value(row).expect("a trade");
            let fill = fill_from(&trade).expect("a fill");
            assert_eq!(fill.size.to_string(), "0.15", "{name}");
        }
    }

    /// The shape the live API answers for an order with no fill yet: an empty fee object, an
    /// average of "0", an `executedAt` though nothing executed, and times to the microsecond.
    #[test]
    fn an_unfilled_order_shows_no_fill_fee_or_average() {
        let order: OrderDto = serde_json::from_value(json!({
            "id": "o", "pair": "BTC-EUR", "side": "Sell", "type": "Limit", "status": "new",
            "pricedIn": "BTC", "quantity": "0.00049", "amount": "39.5", "limitPrice": "80000.00",
            "triggerPrice": null, "filledQuantity": "0", "filledAmount": "0",
            "filledPercentage": "0.00", "filledAveragePrice": "0",
            "fee": {"amount": null, "currency": null}, "timeInForce": "GTC",
            "updatedAt": "2026-08-29T07:09:11.548183Z",
            "createdAt": "2026-08-29T07:09:10.892300Z",
            "executedAt": "2026-08-29T07:09:10.879581Z", "endTime": null,
        }))
        .expect("an order");
        let order = order_from(&order).expect("an order");
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.average_price, None);
        assert!(order.filled_size.is_zero() && order.fees.is_zero());
        assert_eq!(
            order.created_ms,
            parse_rfc3339_ms("2026-08-29T07:09:10.892Z")
        );
    }
}
