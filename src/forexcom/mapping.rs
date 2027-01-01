//! Between CIAPI's answers and this crate's vocabulary.

use std::collections::HashMap;

use rust_decimal::Decimal;
use serde_json::Value;

use super::{market_id, wire};
use crate::model::position::{MarginSummary, Position, PositionSide};
use crate::model::types::{
    AccountId, LiveFill, LiveOrder, OrderId, OrderSize, OrderStatus, OrderType, ProductId, Side,
    StopDirection, TimeInForce,
};

/// CIAPI's order states, as its public descriptions number them.
const PENDING: i64 = 1;
const ACCEPTED: i64 = 2;
const OPEN: i64 = 3;
const CANCELLED: i64 = 4;
const REJECTED: i64 = 5;
const SUSPENDED: i64 = 6;
const YELLOW_CARD: i64 = 8;
const CLOSED: i64 = 9;
const RED_CARD: i64 = 10;
const TRIGGERED: i64 = 11;

/// CIAPI spells the field both ways.
const QUANTITY: [&str; 2] = ["Quantity", "Qauantity"];

/// Which order a position carries: its stop or its limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attached {
    Stop,
    Limit,
}

impl Attached {
    pub const ALL: [(Self, &'static str); 2] =
        [(Self::Stop, "StopOrder"), (Self::Limit, "LimitOrder")];
}

fn side_of(row: &Value) -> Option<Side> {
    let direction = wire::text(row, &["Direction"])?;
    if direction.eq_ignore_ascii_case("buy") {
        Some(Side::Buy)
    } else if direction.eq_ignore_ascii_case("sell") {
        Some(Side::Sell)
    } else {
        None
    }
}

fn product_of(row: &Value) -> Option<ProductId> {
    let id = market_id(wire::text(row, &["MarketName"])?);
    (!id.is_empty()).then(|| ProductId::new(id))
}

fn positive(row: &Value, names: &[&str]) -> Option<Decimal> {
    wire::decimal(row, names).filter(|v| *v > Decimal::ZERO)
}

fn order_id(row: &Value) -> Option<OrderId> {
    wire::integer(row, &["OrderId"])
        .filter(|id| *id > 0)
        .map(|id| OrderId::new(id.to_string()))
}

/// A position, or `Ok(None)` for a row that holds nothing. A row that holds something and cannot
/// be read is an error: a position left out of the list would look closed.
pub fn position_from(
    row: &Value,
    account: &AccountId,
    currency: &str,
) -> Result<Option<Position>, ()> {
    let size = wire::decimal(row, &QUANTITY).ok_or(())?;
    if size.is_zero() {
        return Ok(None);
    }
    let side = match side_of(row).ok_or(())? {
        Side::Buy => PositionSide::Long,
        Side::Sell => PositionSide::Short,
    };
    Ok(Some(Position {
        account: account.clone(),
        id: Some(order_id(row).ok_or(())?.as_str().to_owned()),
        product: product_of(row).ok_or(())?,
        side,
        size: size.abs(),
        closable_size: None,
        // The opening price: `Price` in the version 1 answer, `TriggerPrice` in one description.
        entry_price: positive(row, &["Price", "TriggerPrice"]).ok_or(())?,
        mark_price: None,
        liquidation_price: None,
        leverage: None,
        margin_mode: None,
        margin: None,
        unrealized_pnl: None,
        realized_pnl: None,
        settle_asset: currency.to_owned(),
    }))
}

pub fn margin_from(row: &Value, account: &AccountId, currency: &str) -> Option<MarginSummary> {
    let wallet_balance = wire::decimal(row, &["Cash"]);
    let equity = wire::decimal(row, &["NetEquity"]);
    let available_margin = wire::decimal(row, &["TradableFunds", "TradeableFunds"]);
    if wallet_balance.is_none() && equity.is_none() && available_margin.is_none() {
        return None;
    }
    Some(MarginSummary {
        account: account.clone(),
        asset: wire::text(row, &["CurrencyIsoCode", "CurrencyISO"])
            .unwrap_or(currency)
            .to_owned(),
        wallet_balance,
        equity,
        available_margin,
        used_margin: wire::decimal(row, &["Margin"]),
        unrealized_pnl: wire::decimal(row, &["OpenTradeEquity"]),
    })
}

fn status(code: Option<i64>, otherwise: OrderStatus) -> OrderStatus {
    match code {
        Some(PENDING | YELLOW_CARD) => OrderStatus::Pending,
        Some(ACCEPTED | SUSPENDED | TRIGGERED) => OrderStatus::Open,
        Some(CANCELLED) => OrderStatus::Cancelled,
        Some(REJECTED | RED_CARD) => OrderStatus::Failed,
        Some(CLOSED) => OrderStatus::Filled,
        _ => otherwise,
    }
}

/// What the numbers of an order's duration stand for, as CIAPI's `OrderApplicability` lookup
/// names them: the numbers themselves are not published.
pub type Durations = HashMap<i64, Duration>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Duration {
    GoodTilCancelled,
    Day,
    GoodTilDate,
}

impl Duration {
    /// The duration a name stands for: `GTC`, `GFD`, `GTD`/`GTT` or the words they shorten.
    fn named(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let has = |part: &str| name.contains(part);
        if has("gtc") || has("cancel") {
            Some(Self::GoodTilCancelled)
        } else if has("gtd") || has("gtt") || has("date") || has("time") {
            Some(Self::GoodTilDate)
        } else if has("gfd") || has("day") {
            Some(Self::Day)
        } else {
            None
        }
    }
}

/// The lookup's answer: `{"ApiLookupDTOList": [{"Id", "Description", …}]}`.
pub fn durations_from(answer: &Value) -> Durations {
    wire::field(answer, &["ApiLookupDTOList"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = wire::integer(row, &["Id"])?;
            let duration = ["Description", "TranslationText"]
                .iter()
                .find_map(|name| Duration::named(wire::text(row, &[name])?))?;
            Some((id, duration))
        })
        .collect()
}

/// An order's duration, written as a word or as a number of the lookup.
fn tif(row: &Value, durations: &Durations) -> Option<TimeInForce> {
    let names = ["Applicability", "OrderApplicabilityId"];
    let duration = match wire::text(row, &names) {
        Some(word) => Duration::named(word),
        None => durations.get(&wire::integer(row, &names)?).copied(),
    }?;
    match duration {
        Duration::GoodTilCancelled => Some(TimeInForce::GoodTilCancelled),
        Duration::Day => Some(TimeInForce::Day),
        Duration::GoodTilDate => {
            wire::time_ms(row, &["ExpiryDateTimeUTC"]).map(TimeInForce::GoodTilDate)
        }
    }
}

/// Whether a row's duration is a number, which only the lookup can read.
pub fn duration_is_numbered(row: &Value) -> bool {
    let names = ["Applicability", "OrderApplicabilityId"];
    wire::text(row, &names).is_none() && wire::integer(row, &names).is_some()
}

fn blank(id: OrderId, product: ProductId, side: Side) -> LiveOrder {
    LiveOrder {
        id,
        client_id: None,
        product,
        side,
        order_type: OrderType::Other,
        status: OrderStatus::Open,
        tif: None,
        size: None,
        limit_price: None,
        stop_price: None,
        stop_direction: None,
        post_only: false,
        filled_size: Decimal::ZERO,
        filled_value: Decimal::ZERO,
        average_price: None,
        fees: Decimal::ZERO,
        created_ms: None,
        updated_ms: None,
        reason: None,
        stop_triggered: false,
    }
}

/// A working order of the stop and limit list. The list's `Type` numbers are not documented, so
/// the order is [`OrderType::Other`] with its price, until a position says which it is.
pub fn working_from(row: &Value, durations: &Durations) -> Option<LiveOrder> {
    let mut order = blank(order_id(row)?, product_of(row)?, side_of(row)?);
    let code = wire::integer(row, &["Status", "StatusId"]);
    // A working order in state 3 ("open") has not filled: it is in the list of orders that wait.
    order.status = status(code, OrderStatus::Open);
    order.stop_triggered = code == Some(TRIGGERED);
    order.tif = tif(row, durations);
    order.size = positive(row, &QUANTITY).map(OrderSize::Base);
    order.stop_price = positive(row, &["TriggerPrice"]);
    order.created_ms = wire::time_ms(row, &["CreatedDateTimeUTC"]);
    order.updated_ms = wire::time_ms(row, &["LastChangedDateTimeUTC"]).or(order.created_ms);
    Some(order)
}

/// The stop or limit order a position row carries, if any. `Err` for one that cannot be read.
pub fn attached_from(
    position: &Value,
    kind: Attached,
    name: &str,
    durations: &Durations,
) -> Result<Option<LiveOrder>, ()> {
    let Some(row) = wire::field(position, &[name]).filter(|row| row.is_object()) else {
        return Ok(None);
    };
    // An empty slot may be written as an order with no id.
    if wire::integer(row, &["OrderId"]).is_none_or(|id| id == 0) {
        return Ok(None);
    }
    // It closes the position it hangs on.
    let side = match side_of(position).ok_or(())? {
        Side::Buy => Side::Sell,
        Side::Sell => Side::Buy,
    };
    let mut order = blank(
        order_id(row).ok_or(())?,
        product_of(position).ok_or(())?,
        side,
    );
    let price = positive(row, &["TriggerPrice"]).ok_or(())?;
    match kind {
        Attached::Stop => {
            order.order_type = OrderType::StopMarket;
            order.stop_price = Some(price);
            order.stop_direction = Some(match side {
                Side::Sell => StopDirection::Down,
                Side::Buy => StopDirection::Up,
            });
        }
        Attached::Limit => {
            order.order_type = OrderType::Limit;
            order.limit_price = Some(price);
        }
    }
    order.tif = tif(row, durations);
    order.size = positive(row, &QUANTITY)
        .or_else(|| positive(position, &QUANTITY))
        .map(OrderSize::Base);
    Ok(Some(order))
}

/// A finished stop or limit order.
pub fn finished_from(row: &Value, durations: &Durations) -> Option<LiveOrder> {
    let mut order = blank(order_id(row)?, product_of(row)?, side_of(row)?);
    let code = wire::integer(row, &["StatusId", "Status"]);
    // In the history, state 3 is an order that filled and left an open position.
    order.status = match code {
        Some(OPEN) => OrderStatus::Filled,
        _ => status(code, OrderStatus::Unknown),
    };
    let size = positive(row, &["OriginalQuantity", "Quantity"]);
    order.size = size.map(OrderSize::Base);
    order.tif = tif(row, durations);
    order.stop_price = positive(row, &["TriggerPrice"]);
    if order.status == OrderStatus::Filled {
        order.average_price = positive(row, &["Price"]);
        order.filled_size = size.unwrap_or_default();
        order.filled_value = order.average_price.unwrap_or_default() * order.filled_size;
    }
    order.created_ms = wire::time_ms(row, &["CreatedDateTimeUtc"]);
    order.updated_ms = wire::time_ms(row, &["LastChangedDateTimeUtc"]).or(order.created_ms);
    Some(order)
}

/// One trade of the history. CIAPI states no commission with it, so the fee is zero.
pub fn fill_from(row: &Value) -> Option<LiveFill> {
    let id = order_id(row)?;
    Some(LiveFill {
        id: id.as_str().to_owned(),
        order_id: id,
        product: product_of(row)?,
        side: side_of(row)?,
        price: positive(row, &["Price"])?,
        // What traded. `Quantity` is what is left of the trade, nothing once it is closed.
        size: positive(row, &["OriginalQuantity", "Quantity", "Qauantity"])?,
        fee: Decimal::ZERO,
        liquidity: None,
        time_ms: wire::time_ms(row, &["ExecutedDateTimeUtc", "LastChangedDateTimeUtc"])?,
    })
}
