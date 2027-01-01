//! tastytrade JSON shapes (the developer documentation and API reference at
//! `developer.tastytrade.com`, read 2026-12-28; `docs/tastytrade.md` says what was verified).
//! Keys are dasherized. Every field is optional on our side: a missing or `null` field never fails
//! a whole page. Money, quantities and ids may arrive as strings or numbers, so they are taken as
//! JSON values and read at the edge.

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::str::FromStr;

use crate::time::parse_rfc3339_ms;

/// `null` as the type's empty value. `#[serde(default)]` covers only a field that is missing.
fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A decimal from a string or a number, never through floating-point arithmetic.
pub fn decimal(value: &Value) -> Option<Decimal> {
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_owned(),
        _ => return None,
    };
    Decimal::from_str(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
}

/// An id or a name from a string or a whole number.
pub fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// An RFC 3339 text, or a number of milliseconds since the epoch.
pub fn time_ms(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => parse_rfc3339_ms(text),
        _ => None,
    }
}

/// One entry of `GET /customers/me/accounts`.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct AccountEntry {
    #[serde(deserialize_with = "or_default")]
    pub account: AccountDto,
    pub authority_level: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct AccountDto {
    #[serde(deserialize_with = "or_default")]
    pub account_number: String,
    pub nickname: Option<String>,
    pub account_type_name: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub is_closed: bool,
}

/// `GET /accounts/{n}/trading-status`.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct TradingStatusDto {
    #[serde(deserialize_with = "or_default")]
    pub is_closed: bool,
    #[serde(deserialize_with = "or_default")]
    pub is_frozen: bool,
}

/// `GET /accounts/{n}/balances`.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct BalanceDto {
    pub cash_balance: Value,
}

/// One item of `GET /accounts/{n}/positions`.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct PositionDto {
    #[serde(deserialize_with = "or_default")]
    pub symbol: String,
    #[serde(deserialize_with = "or_default")]
    pub instrument_type: String,
    pub quantity: Value,
    #[serde(deserialize_with = "or_default")]
    pub quantity_direction: String,
    pub restricted_quantity: Value,
}

/// `GET /instruments/equities/{symbol}`, and each item of `.../active`.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct EquityDto {
    #[serde(deserialize_with = "or_default")]
    pub symbol: String,
    pub description: Option<String>,
    pub short_description: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub is_index: bool,
    pub active: Option<bool>,
    pub halted_at: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub tick_sizes: Vec<TickDto>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TickDto {
    pub value: Value,
    pub threshold: Value,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "kebab-case")]
pub struct OrderDto {
    pub id: Value,
    #[serde(deserialize_with = "or_default")]
    pub status: String,
    #[serde(deserialize_with = "or_default")]
    pub order_type: String,
    #[serde(deserialize_with = "or_default")]
    pub time_in_force: String,
    pub gtc_date: Option<String>,
    pub price: Value,
    pub stop_trigger: Value,
    pub value: Value,
    pub external_identifier: Option<String>,
    pub reject_reason: Option<String>,
    pub received_at: Value,
    pub updated_at: Value,
    /// The id of the order that replaced this one.
    pub replacing_order_id: Value,
    #[serde(deserialize_with = "or_default")]
    pub legs: Vec<LegDto>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "kebab-case")]
pub struct LegDto {
    #[serde(deserialize_with = "or_default")]
    pub instrument_type: String,
    #[serde(deserialize_with = "or_default")]
    pub symbol: String,
    #[serde(deserialize_with = "or_default")]
    pub action: String,
    pub quantity: Value,
    pub remaining_quantity: Value,
    #[serde(deserialize_with = "or_default")]
    pub fills: Vec<FillDto>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "kebab-case")]
pub struct FillDto {
    pub fill_id: Value,
    pub quantity: Value,
    pub fill_price: Value,
    pub filled_at: Value,
}

/// `data` of an order's dry run.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct DryRunDto {
    pub fee_calculation: Option<FeeDto>,
    #[serde(deserialize_with = "or_default")]
    pub warnings: Vec<NoteDto>,
    #[serde(deserialize_with = "or_default")]
    pub errors: Vec<NoteDto>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct FeeDto {
    pub total_fees: Value,
    /// `Debit` (paid) or `Credit` (received).
    pub total_fees_effect: Option<String>,
}

impl FeeDto {
    /// The fees as a cost: negative when they are paid out to the account.
    pub fn cost(&self) -> Option<Decimal> {
        let fees = decimal(&self.total_fees)?;
        Some(match self.total_fees_effect.as_deref() {
            Some("Credit") => -fees,
            _ => fees,
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct NoteDto {
    pub code: Option<String>,
    pub message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nulls_do_not_cost_a_row_or_a_reply() {
        let order: OrderDto = serde_json::from_str(
            r#"{"id":1,"status":"Live","order-type":null,"legs":[{"symbol":"AAPL","action":null,"fills":null}]}"#,
        )
        .unwrap();
        assert!(order.legs[0].fills.is_empty());
        let check: DryRunDto = serde_json::from_str(r#"{"warnings":null,"errors":null}"#).unwrap();
        assert!(check.warnings.is_empty() && check.errors.is_empty());
        let account: AccountEntry =
            serde_json::from_str(r#"{"account":null,"authority-level":null}"#).unwrap();
        assert!(account.account.account_number.is_empty());
    }

    #[test]
    fn fees_paid_to_the_account_are_not_a_cost() {
        let fees = |effect: &str| {
            serde_json::from_value::<FeeDto>(
                serde_json::json!({"total-fees": "0.02", "total-fees-effect": effect}),
            )
            .unwrap()
            .cost()
        };
        assert_eq!(fees("Debit"), Decimal::from_str("0.02").ok());
        assert_eq!(fees("Credit"), Decimal::from_str("-0.02").ok());
    }
}
