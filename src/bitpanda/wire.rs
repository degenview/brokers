//! What Fusion sends, read into Rust. Amounts arrive as decimal strings; a number is read from
//! its own text too, never through arithmetic on a float.

use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::str::FromStr;

pub fn decimal(value: &Value) -> Option<Decimal> {
    let text = match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    Decimal::from_str(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
        .map(|amount| amount.normalize())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairDto {
    pub pair: String,
    pub base_asset: String,
    pub quote_asset: String,
    #[serde(default)]
    pub tick_size: Value,
    #[serde(default)]
    pub size_increment: Value,
    #[serde(default)]
    pub amount_increment: Value,
    #[serde(default)]
    pub min_order_amount: Value,
    #[serde(default)]
    pub max_order_size: Value,
    #[serde(default)]
    pub max_order_amount: Value,
}

#[derive(Debug, Deserialize)]
pub struct BalanceDto {
    pub symbol: String,
    #[serde(default)]
    pub available: Value,
    #[serde(default)]
    pub locked: Value,
}

#[derive(Debug, Deserialize)]
pub struct LevelDto {
    #[serde(default)]
    pub price: Value,
    #[serde(default)]
    pub quantity: Value,
}

#[derive(Debug, Deserialize)]
pub struct BookDto {
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub bids: Vec<LevelDto>,
    #[serde(default)]
    pub asks: Vec<LevelDto>,
}

#[derive(Debug, Deserialize)]
pub struct TierDto {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub fee: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDto {
    pub current_tier: Option<TierDto>,
}

#[derive(Debug, Deserialize)]
pub struct FeeDto {
    #[serde(default)]
    pub amount: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderDto {
    pub id: String,
    pub pair: String,
    pub side: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub priced_in: Option<String>,
    #[serde(default)]
    pub quantity: Value,
    #[serde(default)]
    pub amount: Value,
    #[serde(default)]
    pub limit_price: Value,
    #[serde(default)]
    pub trigger_price: Value,
    #[serde(default)]
    pub filled_quantity: Value,
    #[serde(default)]
    pub filled_amount: Value,
    #[serde(default)]
    pub filled_average_price: Value,
    #[serde(default)]
    pub fee: Option<FeeDto>,
    #[serde(default)]
    pub time_in_force: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub end_time: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeDto {
    pub id: String,
    pub order_id: String,
    pub pair: String,
    pub side: String,
    #[serde(default)]
    pub price: Value,
    /// The quantity in the base asset, whatever its name says.
    #[serde(default)]
    pub amount: Value,
    /// The same figure as some answers name it; Fusion's reference says `amount`.
    #[serde(default)]
    pub quantity: Value,
    #[serde(default)]
    pub fee: Option<FeeDto>,
    #[serde(default)]
    pub executed_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_are_read_from_strings_and_numbers_alike() {
        let read =
            |json: &str| decimal(&serde_json::from_str(json).expect("json")).map(|d| d.to_string());
        assert_eq!(read("\"0.00010000\""), Some("0.0001".to_owned()));
        assert_eq!(read("61200"), Some("61200".to_owned()));
        for bad in ["null", "true", "\"abc\"", "{}"] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }
}
