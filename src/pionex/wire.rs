//! Pionex JSON shapes (the Trade API and Trade WebSocket references at `pionex.com/docs`, read
//! 2026-12-31; the public answers and the refusals were also read from the live service).
//!
//! Amounts and prices arrive as strings, identifiers and times as numbers. Every scalar is read by
//! [`text`], which takes either, so a field that changes its type never fails a whole page.
//!
//! The list of a list answer is the one thing that is **not** optional. An answer without it said
//! nothing: reading it as "no orders" would let a lookup that failed pass for proof that an order
//! does not exist (see [`list_of`]).

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::str::FromStr;

/// A string, number or boolean as text; anything else (null, a list) as empty text.
fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(scalar(&Value::deserialize(deserializer)?))
}

/// A string, number or boolean as text; anything else as empty text.
pub fn scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    }
}

/// `"0.0001"`, `"1e-06"` or `""` (absent).
pub fn parse_decimal(text: &str) -> Option<Decimal> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Decimal::from_str(text)
        .or_else(|_| Decimal::from_scientific(text))
        .ok()
}

/// A decimal above zero.
pub fn positive(text: &str) -> Option<Decimal> {
    parse_decimal(text).filter(|value| *value > Decimal::ZERO)
}

/// Milliseconds since the epoch, or `None` when the field is absent or zero.
pub fn parse_ms(text: &str) -> Option<i64> {
    text.trim().parse::<i64>().ok().filter(|ms| *ms > 0)
}

/// The rows under `name`, or `None` when the answer has no such list.
pub fn list_of<'a>(data: &'a Value, name: &str) -> Option<&'a Vec<Value>> {
    data.get(name)?.as_array()
}

/// One row of `GET /api/v1/common/symbols`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SymbolDto {
    pub symbol: String,
    /// `SPOT` or `PERP`.
    #[serde(rename = "type")]
    pub kind: String,
    pub base_currency: String,
    pub quote_currency: String,
    /// Decimal places of a size, a price and the amount of a market buy.
    pub base_precision: Option<u32>,
    pub quote_precision: Option<u32>,
    pub amount_precision: Option<u32>,
    #[serde(deserialize_with = "text")]
    pub min_amount: String,
    /// The limits of a limit order's size.
    #[serde(deserialize_with = "text")]
    pub min_trade_size: String,
    #[serde(deserialize_with = "text")]
    pub max_trade_size: String,
    /// The limits of a market sale's size.
    #[serde(deserialize_with = "text")]
    pub min_trade_dumping: String,
    #[serde(deserialize_with = "text")]
    pub max_trade_dumping: String,
    pub enable: Option<bool>,
    /// The highest price of a buy and the lowest of a sale, as multiples of the market's price.
    #[serde(deserialize_with = "text")]
    pub buy_ceiling: String,
    #[serde(deserialize_with = "text")]
    pub sell_floor: String,
}

/// One coin of the trading account.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BalanceDto {
    #[serde(deserialize_with = "text")]
    pub coin: String,
    #[serde(deserialize_with = "text")]
    pub free: String,
    #[serde(deserialize_with = "text")]
    pub frozen: String,
}

/// An order, as every order endpoint and the account stream carry it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrderDto {
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(rename = "type", deserialize_with = "text")]
    pub kind: String,
    #[serde(deserialize_with = "text")]
    pub side: String,
    #[serde(deserialize_with = "text")]
    pub price: String,
    #[serde(deserialize_with = "text")]
    pub size: String,
    /// The amount to spend of a market buy. The account stream does not carry it.
    #[serde(deserialize_with = "text")]
    pub amount: String,
    #[serde(deserialize_with = "text")]
    pub filled_size: String,
    #[serde(deserialize_with = "text")]
    pub filled_amount: String,
    #[serde(deserialize_with = "text")]
    pub fee: String,
    #[serde(deserialize_with = "text")]
    pub fee_coin: String,
    /// `OPEN` or `CLOSED`, and nothing more.
    #[serde(deserialize_with = "text")]
    pub status: String,
    #[serde(rename = "IOC")]
    pub ioc: Option<bool>,
    #[serde(deserialize_with = "text")]
    pub client_order_id: String,
    #[serde(deserialize_with = "text")]
    pub create_time: String,
    #[serde(deserialize_with = "text")]
    pub update_time: String,
}

/// One trade of ours.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FillDto {
    #[serde(deserialize_with = "text")]
    pub id: String,
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub side: String,
    #[serde(deserialize_with = "text")]
    pub role: String,
    #[serde(deserialize_with = "text")]
    pub price: String,
    #[serde(deserialize_with = "text")]
    pub size: String,
    #[serde(deserialize_with = "text")]
    pub fee: String,
    #[serde(deserialize_with = "text")]
    pub fee_coin: String,
    #[serde(deserialize_with = "text")]
    pub timestamp: String,
}

/// Every row of `rows` as a `T`; a row that cannot be read is skipped, so one odd row never fails
/// a whole list.
pub fn read_rows<T: serde::de::DeserializeOwned>(rows: &[Value]) -> Vec<T> {
    rows.iter()
        .filter_map(|row| serde_json::from_value(row.clone()).ok())
        .collect()
}
