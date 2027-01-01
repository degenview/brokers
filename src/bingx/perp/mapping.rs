//! Between BingX's perpetual futures answers and this crate's vocabulary.

use std::collections::HashMap;

use rust_decimal::Decimal;

use super::wire::{ContractDto, MarginDto, PositionDto, SwapFillDto, SwapOrderDto};
use crate::bingx::mapping::{compound_id, side_from, status, symbol_of};
use crate::bingx::wire::{parse_decimal, parse_ms};
use crate::model::position::{MarginMode, MarginSummary, Position, PositionSide};
use crate::model::types::{
    AccountId, ActsOn, ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderId, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions,
};
use crate::time::parse_rfc3339_ms;

fn positive(text: &str) -> Option<Decimal> {
    parse_decimal(text).filter(|v| *v > Decimal::ZERO)
}

/// A position, or `Ok(None)` for a row that holds nothing. A row that holds something and cannot
/// be read is an error: a position left out of the list would look closed.
pub fn position_from(
    dto: &PositionDto,
    account: &AccountId,
    marks: &HashMap<String, Decimal>,
    settles_in: Option<&str>,
) -> Result<Option<Position>, ()> {
    let amount = parse_decimal(&dto.position_amt).ok_or(())?;
    if amount.is_zero() {
        return Ok(None);
    }
    let side = match dto.position_side.to_ascii_uppercase().as_str() {
        "LONG" => PositionSide::Long,
        "SHORT" => PositionSide::Short,
        "BOTH" if amount > Decimal::ZERO => PositionSide::Long,
        "BOTH" => PositionSide::Short,
        _ => return Err(()),
    };
    if dto.symbol.is_empty() {
        return Err(());
    }
    Ok(Some(Position {
        account: account.clone(),
        id: (!dto.position_id.is_empty()).then(|| dto.position_id.clone()),
        product: ProductId::new(&dto.symbol),
        side,
        size: amount.abs(),
        closable_size: parse_decimal(&dto.available_amt).map(|v| v.abs()),
        entry_price: positive(&dto.avg_price).ok_or(())?,
        mark_price: positive(&dto.mark_price).or_else(|| marks.get(&dto.symbol).copied()),
        // Zero (and a negative figure) is how a venue says there is none.
        liquidation_price: positive(&dto.liquidation_price),
        leverage: positive(&dto.leverage),
        margin_mode: match dto.isolated.to_ascii_lowercase().as_str() {
            "true" => Some(MarginMode::Isolated),
            "false" => Some(MarginMode::Cross),
            _ => None,
        },
        margin: parse_decimal(&dto.initial_margin),
        unrealized_pnl: parse_decimal(&dto.unrealized_profit),
        realized_pnl: parse_decimal(&dto.realised_profit),
        settle_asset: if dto.currency.is_empty() {
            settles_in.map_or_else(|| settle_of(&dto.symbol), str::to_owned)
        } else {
            dto.currency.clone()
        },
    }))
}

/// The quote asset of a market name, which is what a linear contract settles in.
fn settle_of(symbol: &str) -> String {
    symbol
        .rsplit_once('-')
        .map(|(_, quote)| quote.to_owned())
        .unwrap_or_default()
}

pub fn margin_from(dto: &MarginDto, account: &AccountId) -> Option<MarginSummary> {
    if dto.asset.is_empty() {
        return None;
    }
    // A settlement asset the account never held is listed with every figure empty.
    let figures = [&dto.balance, &dto.equity, &dto.available_margin];
    if figures.iter().all(|text| text.is_empty()) {
        return None;
    }
    Some(MarginSummary {
        account: account.clone(),
        asset: dto.asset.clone(),
        wallet_balance: parse_decimal(&dto.balance),
        equity: parse_decimal(&dto.equity),
        available_margin: parse_decimal(&dto.available_margin),
        used_margin: parse_decimal(&dto.used_margin),
        unrealized_pnl: parse_decimal(&dto.unrealized_profit),
    })
}

/// One step of a number with `places` decimal places.
fn step(places: &str) -> Option<Decimal> {
    let places: u32 = places.parse().ok().filter(|places| *places <= 18)?;
    Some(Decimal::new(1, places))
}

/// A contract's rules, or `None` when BingX did not state them all.
pub fn spec_from(dto: &ContractDto, now_ms: i64) -> Option<ProductSpec> {
    if symbol_of(&dto.symbol).as_deref() != Some(dto.symbol.as_str()) {
        return None;
    }
    let (base, quote) = dto.symbol.split_once('-')?;
    let price_increment = step(&dto.price_precision)?;
    Some(ProductSpec {
        id: ProductId::new(&dto.symbol),
        base: base.to_owned(),
        quote: quote.to_owned(),
        display_name: dto.symbol.clone(),
        price_increment,
        price_figures: None,
        base_increment: step(&dto.quantity_precision)?,
        quote_increment: price_increment,
        base_min: positive(&dto.trade_min_quantity)?,
        base_max: None,
        quote_min: positive(&dto.trade_min_usdt)?,
        quote_max: None,
        restrictions: Restrictions {
            offline: dto.status != "1",
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    })
}

/// The futures lists write `PARTIALLYFILLED` where the spot ones write `PARTIALLY_FILLED`, and
/// call a resting order `PENDING` as well as `NEW`.
fn swap_status(text: &str) -> OrderStatus {
    if ["PARTIALLYFILLED", "PENDING"]
        .iter()
        .any(|resting| text.eq_ignore_ascii_case(resting))
    {
        OrderStatus::Open
    } else {
        status(text)
    }
}

/// The position an order is for. In hedge mode every order names its leg; in one-way mode it is
/// `BOTH`, and `reduceOnly` says whether it may only make the position smaller.
fn acts_on(dto: &SwapOrderDto) -> ActsOn {
    let is = |text: &str, word: &str| text.eq_ignore_ascii_case(word);
    let side = dto.position_side.as_str();
    let (reduces, may_open) = (is(&dto.reduce_only, "true"), is(&dto.reduce_only, "false"));
    if is(side, "LONG") {
        ActsOn::Leg(PositionSide::Long)
    } else if is(side, "SHORT") {
        ActsOn::Leg(PositionSide::Short)
    } else if is(side, "BOTH") && (reduces || may_open) {
        ActsOn::Market {
            reduce_only: reduces,
        }
    } else {
        ActsOn::NotStated
    }
}

pub fn order_from(dto: &SwapOrderDto) -> Option<LiveOrder> {
    if dto.symbol.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    let side = side_from(&dto.side)?;
    let order_type = match dto.kind.to_ascii_uppercase().as_str() {
        "MARKET" => OrderType::Market,
        "LIMIT" => OrderType::Limit,
        "STOP" | "TRIGGER_LIMIT" => OrderType::StopLimit,
        "STOP_MARKET" | "TRIGGER_MARKET" => OrderType::StopMarket,
        "TAKE_PROFIT" => OrderType::TakeProfit,
        "TAKE_PROFIT_MARKET" => OrderType::TakeProfitMarket,
        _ => OrderType::Other,
    };
    let filled_size = parse_decimal(&dto.executed_qty)
        .filter(|v| *v >= Decimal::ZERO)
        .unwrap_or(Decimal::ZERO);
    let average_price = positive(&dto.avg_price);
    let created = parse_ms(&dto.time);
    let updated = parse_ms(&dto.update_time);
    Some(LiveOrder {
        id: OrderId::new(compound_id(&dto.symbol, &dto.order_id)),
        client_id: (!dto.client_order_id.is_empty())
            .then(|| ClientOrderId::new(&dto.client_order_id)),
        product: ProductId::new(&dto.symbol),
        side,
        order_type,
        status: swap_status(&dto.status),
        tif: None,
        size: positive(&dto.orig_qty).map(OrderSize::Base),
        // A market order's `price` is not a limit.
        limit_price: match order_type {
            OrderType::Limit | OrderType::StopLimit | OrderType::TakeProfit => positive(&dto.price),
            _ => None,
        },
        stop_price: match order_type {
            OrderType::Market | OrderType::Limit => None,
            _ => positive(&dto.stop_price),
        },
        stop_direction: None,
        post_only: false,
        filled_size,
        // BingX rounds `cumQuote` to whole units, so the average price is the better figure.
        filled_value: average_price
            .and_then(|price| price.checked_mul(filled_size))
            .or_else(|| positive(&dto.cum_quote))
            .unwrap_or(Decimal::ZERO),
        average_price,
        fees: parse_decimal(&dto.commission).map_or(Decimal::ZERO, |fee| fee.abs()),
        created_ms: (created > 0).then_some(created),
        updated_ms: [updated, created].into_iter().find(|ms| *ms > 0),
        reason: None,
        acts_on: acts_on(dto),
        stop_triggered: false,
    })
}

/// Milliseconds from a fill's time, written as a number or as `2026-12-22T10:20:30.000+08:00`.
fn fill_time(dto: &SwapFillDto) -> Option<i64> {
    [&dto.filled_tm, &dto.filled_time]
        .into_iter()
        .find_map(|text| {
            let number = parse_ms(text);
            (number > 0).then_some(number).or_else(|| iso_ms(text))
        })
}

/// An ISO 8601 time, with the offset written `+0800` or `+08:00`.
fn iso_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let split = text.len().checked_sub(5)?;
    let compact = text.is_char_boundary(split)
        && text[split..].starts_with(['+', '-'])
        && text[split + 1..].bytes().all(|b| b.is_ascii_digit());
    if compact {
        let (head, minutes) = text.split_at(text.len() - 2);
        parse_rfc3339_ms(&format!("{head}:{minutes}"))
    } else {
        parse_rfc3339_ms(text)
    }
}

/// One fill. The fee is in the settlement asset, as BingX charges futures fees in it.
pub fn fill_from(dto: &SwapFillDto) -> Option<LiveFill> {
    if dto.symbol.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    let price = positive(&dto.price)?;
    let size = positive(&dto.qty).or_else(|| positive(&dto.volume))?;
    let time_ms = fill_time(dto)?;
    // Where no trade id is given, the figures of the fill stand for one.
    let id = if dto.trade_id.is_empty() {
        format!("{}-{time_ms}-{price}-{size}", dto.order_id)
    } else {
        format!("{}-{}", dto.order_id, dto.trade_id)
    };
    Some(LiveFill {
        id: compound_id(&dto.symbol, &id),
        order_id: OrderId::new(compound_id(&dto.symbol, &dto.order_id)),
        product: ProductId::new(&dto.symbol),
        side: side_from(&dto.side)?,
        price,
        size,
        fee: parse_decimal(&dto.commission).map_or(Decimal::ZERO, |fee| fee.abs()),
        liquidity: match dto.role.to_ascii_lowercase().as_str() {
            "maker" => Some(Liquidity::Maker),
            "taker" => Some(Liquidity::Taker),
            _ => None,
        },
        time_ms,
        cause: Default::default(),
    })
}
