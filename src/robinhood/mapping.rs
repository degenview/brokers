//! Between Robinhood's shapes and the neutral model. Pure.

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::wire::{OrderConfigDto, OrderDto, PairDto, decimal, time_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType,
    ProductId, ProductSpec, Restrictions, Side, StopDirection, TimeInForce,
};

/// The one quote currency of the Crypto Trading API.
const QUOTE: &str = "USD";

/// `BTC-USD` for `BTC-USD`, `btc/usd` or `BTCUSD`; `None` for anything that is not a US dollar
/// market, so nothing else is ever traded as one.
pub fn symbol_of(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_uppercase().replace('/', "-");
    let base = match text.split_once('-') {
        Some((base, QUOTE)) => base,
        Some(_) => return None,
        None => text.strip_suffix(QUOTE)?,
    };
    (!base.is_empty() && base.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| format!("{base}-{QUOTE}"))
}

/// Whether the account can only sell in this market.
pub fn is_sell_only(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "sellonly" | "sell_only"
    )
}

/// A market's rules, or `None` when Robinhood does not state all of them: a rule is never taken
/// from another field. `fee_tiers` says which version's list this is: version 1 states a minimum
/// size in the asset, version 2 a minimum amount in dollars.
pub fn spec_from(pair: &PairDto, fee_tiers: bool, now_ms: i64) -> Option<ProductSpec> {
    let symbol = symbol_of(&pair.symbol)?;
    let base_increment = positive(&pair.asset_increment)?;
    let quote_increment = positive(&pair.quote_increment)?;
    let (base_min, quote_min) = if fee_tiers {
        // Version 2 states the smallest order as money; the smallest size is one step.
        (base_increment, positive(&pair.min_order_amount)?)
    } else {
        (positive(&pair.min_order_size)?, Decimal::ZERO)
    };
    let status = pair.status.to_ascii_lowercase();
    Some(ProductSpec {
        id: ProductId::new(&symbol),
        base: pair.asset_code.to_ascii_uppercase(),
        quote: pair.quote_code.to_ascii_uppercase(),
        display_name: symbol,
        price_increment: quote_increment,
        price_figures: None,
        base_increment,
        quote_increment,
        base_min,
        base_max: positive(&pair.max_order_size),
        quote_min,
        quote_max: None,
        restrictions: Restrictions {
            trading_disabled: matches!(status.as_str(), "untradable" | "unavailable"),
            view_only: pair.is_api_tradable == Some(false),
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    })
}

fn positive(value: &Value) -> Option<Decimal> {
    decimal(value).filter(|amount| *amount > Decimal::ZERO)
}

fn status_of(state: &str) -> OrderStatus {
    match state {
        "pending" => OrderStatus::Pending,
        "open" | "partially_filled" => OrderStatus::Open,
        "filled" => OrderStatus::Filled,
        "canceled" | "cancelled" => OrderStatus::Cancelled,
        "failed" => OrderStatus::Failed,
        _ => OrderStatus::Unknown,
    }
}

/// An order as the neutral model has it, or `None` for one whose side cannot be read (showing it
/// as a buy or a sell would be a guess).
pub fn order_from(order: &OrderDto) -> Option<LiveOrder> {
    let side = match order.side.as_str() {
        "buy" => Side::Buy,
        "sell" => Side::Sell,
        _ => return None,
    };
    let (order_type, config) = match order.kind.as_str() {
        "market" => (OrderType::Market, &order.market_order_config),
        "limit" => (OrderType::Limit, &order.limit_order_config),
        "stop_limit" => (OrderType::StopLimit, &order.stop_limit_order_config),
        // A stop-market, which can be shown and cancelled but not created here.
        "stop_loss" => (OrderType::Other, &order.stop_loss_order_config),
        _ => (OrderType::Other, &None),
    };
    let empty = OrderConfigDto::default();
    let config = config.as_ref().unwrap_or(&empty);
    let size = positive(&config.asset_quantity)
        .map(OrderSize::Base)
        .or_else(|| positive(&config.quote_amount).map(OrderSize::Quote));
    let stop_price = positive(&config.stop_price);
    // Robinhood has no direction to choose: a buy stop triggers on the way up, a sell stop on the
    // way down.
    let stop_direction = stop_price.map(|_| match side {
        Side::Buy => StopDirection::Up,
        Side::Sell => StopDirection::Down,
    });
    let tif = match config.time_in_force.as_deref() {
        Some("gtc") => Some(TimeInForce::GoodTilCancelled),
        Some("gfd") => Some(TimeInForce::Day),
        _ => None,
    };
    let filled_size = decimal(&order.filled_asset_quantity).unwrap_or(Decimal::ZERO);
    let average_price = positive(&order.average_price);
    let executed: Decimal = order
        .executions
        .iter()
        .flatten()
        .filter_map(|e| Some(positive(&e.effective_price)? * positive(&e.quantity)?))
        .sum();
    let filled_value = if executed > Decimal::ZERO {
        executed
    } else {
        average_price.map_or(Decimal::ZERO, |price| price * filled_size)
    };
    Some(LiveOrder {
        id: OrderId::new(&order.id),
        client_id: order
            .client_order_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(ClientOrderId::new),
        product: ProductId::new(symbol_of(&order.symbol).unwrap_or_else(|| order.symbol.clone())),
        side,
        order_type,
        status: status_of(&order.state),
        tif,
        size,
        limit_price: positive(&config.limit_price),
        stop_price,
        stop_direction,
        post_only: false,
        filled_size,
        filled_value,
        average_price,
        fees: decimal(&order.fee_charged).unwrap_or(Decimal::ZERO),
        created_ms: order.created_at.as_deref().and_then(time_ms),
        updated_ms: order.updated_at.as_deref().and_then(time_ms),
        reason: None,
        acts_on: Default::default(),
        stop_triggered: stop_price.is_some() && filled_size > Decimal::ZERO,
    })
}

fn tif_word(tif: TimeInForce) -> Result<&'static str> {
    match tif {
        TimeInForce::GoodTilCancelled => Ok("gtc"),
        TimeInForce::Day => Ok("gfd"),
        _ => Err(BrokerError::unsupported(
            "Robinhood takes good-til-cancelled and good-for-day orders only.",
        )),
    }
}

/// The body that places `draft`. Amounts are written as strings, exactly. `fee_tiers` says which
/// version's body this is: version 1 gives a limit order no time in force, so one there stays
/// until it is cancelled.
pub fn order_body(draft: &OrderDraft, client_id: &ClientOrderId, fee_tiers: bool) -> Result<Value> {
    let amount = |value: Decimal| Value::String(value.normalize().to_string());
    let mut config = Map::new();
    let kind = match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market {
            size: OrderSize::Base(size),
        } => {
            config.insert("asset_quantity".into(), amount(*size));
            "market"
        }
        OrderKind::Market {
            size: OrderSize::Quote(_),
        } => {
            return Err(BrokerError::unsupported(
                "A Robinhood market order is sized in the asset, not in dollars.",
            ));
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            if *post_only {
                return Err(BrokerError::unsupported(
                    "Robinhood has no post-only orders.",
                ));
            }
            config.insert("asset_quantity".into(), amount(*base_size));
            config.insert("limit_price".into(), amount(*price));
            if fee_tiers {
                config.insert("time_in_force".into(), tif_word(*tif)?.into());
            } else if *tif != TimeInForce::GoodTilCancelled {
                return Err(BrokerError::unsupported(
                    "Without fee tiers, a Robinhood limit order stays until it is cancelled.",
                ));
            }
            "limit"
        }
        OrderKind::StopLimit {
            base_size,
            stop_price,
            limit_price,
            direction,
            tif,
        } => {
            let natural = match draft.side {
                Side::Buy => StopDirection::Up,
                Side::Sell => StopDirection::Down,
            };
            if *direction != natural {
                return Err(BrokerError::unsupported(
                    "A Robinhood stop buys as the price rises and sells as it falls.",
                ));
            }
            config.insert("asset_quantity".into(), amount(*base_size));
            config.insert("limit_price".into(), amount(*limit_price));
            config.insert("stop_price".into(), amount(*stop_price));
            config.insert("time_in_force".into(), tif_word(*tif)?.into());
            "stop_limit"
        }
    };
    let mut body = json!({
        "symbol": draft.product.as_str(),
        "client_order_id": client_id.as_str(),
        "side": match draft.side { Side::Buy => "buy", Side::Sell => "sell" },
        "type": kind,
    });
    body[format!("{kind}_order_config")] = Value::Object(config);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::test_support::d;

    fn draft(side: Side, kind: OrderKind) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTC-USD"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    #[test]
    fn a_limit_order_is_written_as_the_specification_has_it() {
        let body = order_body(
            &draft(
                Side::Buy,
                OrderKind::Limit {
                    base_size: d("0.00100"),
                    price: d("90000.50"),
                    tif: TimeInForce::GoodTilCancelled,
                    post_only: false,
                },
            ),
            &ClientOrderId::new("c-1"),
            true,
        )
        .expect("a body");
        assert_eq!(
            body,
            json!({
                "symbol": "BTC-USD", "client_order_id": "c-1", "side": "buy", "type": "limit",
                "limit_order_config": {
                    "asset_quantity": "0.001", "limit_price": "90000.5", "time_in_force": "gtc"
                }
            })
        );
    }

    #[test]
    fn a_limit_order_without_fee_tiers_has_no_time_in_force() {
        let limit = |tif| {
            draft(
                Side::Buy,
                OrderKind::Limit {
                    base_size: d("1"),
                    price: d("2"),
                    tif,
                    post_only: false,
                },
            )
        };
        let id = ClientOrderId::new("c-1");
        let body = order_body(&limit(TimeInForce::GoodTilCancelled), &id, false).expect("a body");
        assert_eq!(
            body["limit_order_config"],
            json!({"asset_quantity": "1", "limit_price": "2"})
        );
        // It would rest past the day it was meant for.
        assert!(order_body(&limit(TimeInForce::Day), &id, false).is_err());
    }

    #[test]
    fn what_robinhood_cannot_do_is_refused_before_it_is_sent() {
        let id = ClientOrderId::new("c-1");
        let refused = [
            OrderKind::Market {
                size: OrderSize::Quote(d("10")),
            },
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::FillOrKill,
                post_only: false,
            },
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::GoodTilCancelled,
                post_only: true,
            },
            // A sell stop that triggers on the way up.
            OrderKind::StopLimit {
                base_size: d("1"),
                stop_price: d("2"),
                limit_price: d("2"),
                direction: StopDirection::Up,
                tif: TimeInForce::GoodTilCancelled,
            },
        ];
        for kind in refused {
            assert!(
                order_body(&draft(Side::Sell, kind.clone()), &id, true).is_err(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_market_that_does_not_state_its_rules_is_not_offered() {
        let pair = |min_size: Value, min_amount: Value| PairDto {
            symbol: "BTC-USD".into(),
            asset_code: "BTC".into(),
            quote_code: "USD".into(),
            asset_increment: json!("0.000001"),
            quote_increment: json!("0.01"),
            max_order_size: json!("20"),
            min_order_size: min_size,
            min_order_amount: min_amount,
            status: "tradable".into(),
            is_api_tradable: None,
        };
        let spread = spec_from(&pair(json!("0.0001"), Value::Null), false, 0).expect("rules");
        assert_eq!(spread.base_min, d("0.0001"));
        assert_eq!(spread.quote_min, Decimal::ZERO);
        let fees = spec_from(&pair(Value::Null, json!("1")), true, 0).expect("rules");
        assert_eq!(fees.base_min, d("0.000001"));
        assert_eq!(fees.quote_min, d("1"));
        assert!(spec_from(&pair(Value::Null, json!("1")), false, 0).is_none());
        assert!(spec_from(&pair(json!("0.0001"), Value::Null), true, 0).is_none());
    }
}
