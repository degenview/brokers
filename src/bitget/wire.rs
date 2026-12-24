//! Bitget v3 JSON shapes (the OpenAPI of Bitget's agent SDK and the examples other clients record,
//! read 2026-12-24; the public market answers and error envelopes were also read from the live
//! service). Every private shape is **inferred**, none was seen with a real key.
//!
//! Every scalar is read by [`text`], which takes a string, a number or a boolean and keeps the
//! text, and is parsed with [`parse_decimal`] at the edge. A missing field never fails a whole
//! page. The list of a list answer is the one thing that is **not** optional: an answer with no
//! list is an answer that said nothing, and reading it as "no orders" would let a failed lookup
//! pass for proof that an order does not exist. An explicit `null` is an empty list.

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::str::FromStr;

/// A string, number or boolean as text; anything else (null, a list) as empty text.
pub fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    })
}

/// A list that may be `null` (empty) but not absent.
fn list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

pub fn parse_decimal(text: &str) -> Option<Decimal> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Decimal::from_str(text)
        .or_else(|_| Decimal::from_scientific(text))
        .ok()
}

/// Milliseconds from the text Bitget writes them in, or 0.
pub fn parse_ms(text: &str) -> i64 {
    text.trim().parse::<i64>().unwrap_or(0)
}

/// `GET /api/v3/account/info`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccountInfo {
    #[serde(deserialize_with = "text")]
    pub user_id: String,
    /// `read_only` or `read_and_write` as sent; Bitget's pages write them with hyphens, and demo
    /// keys may say `readonly`. See [`AccountInfo::read_only`].
    #[serde(deserialize_with = "text")]
    pub perm_type: String,
    /// `uta_mgt`, `uta_trade`, `withdraw`, ...
    pub permissions: Vec<String>,
}

impl AccountInfo {
    /// Whether the key may only read, in any spelling of it.
    pub fn read_only(&self) -> bool {
        let letters: String = self
            .perm_type
            .chars()
            .filter(char::is_ascii_alphabetic)
            .collect();
        letters.eq_ignore_ascii_case("readonly")
    }
}

/// `GET /api/v3/account/settings`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// `unified`, `hybrid`, `upgrading` or `switching`.
    #[serde(deserialize_with = "text")]
    pub account_mode: String,
}

/// `GET /api/v3/account/assets`: only holdings above zero are listed.
#[derive(Debug, Deserialize)]
pub struct Assets {
    #[serde(deserialize_with = "list")]
    pub assets: Vec<AssetDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AssetDto {
    #[serde(deserialize_with = "text")]
    pub coin: String,
    #[serde(deserialize_with = "text")]
    pub available: String,
    #[serde(deserialize_with = "text")]
    pub locked: String,
}

/// One market of `GET /api/v3/market/instruments?category=SPOT`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct InstrumentDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub base_coin: String,
    #[serde(deserialize_with = "text")]
    pub quote_coin: String,
    #[serde(deserialize_with = "text")]
    pub min_order_qty: String,
    /// `0` is no limit.
    #[serde(deserialize_with = "text")]
    pub max_order_qty: String,
    #[serde(deserialize_with = "text")]
    pub price_precision: String,
    #[serde(deserialize_with = "text")]
    pub quantity_precision: String,
    #[serde(deserialize_with = "text")]
    pub quote_precision: String,
    #[serde(deserialize_with = "text")]
    pub min_order_amount: String,
    #[serde(deserialize_with = "text")]
    pub max_market_order_amount: String,
    /// `listed`, `online`, `limit_open`, `offline` or `restrictedAPI`.
    #[serde(deserialize_with = "text")]
    pub status: String,
    /// `yes` for a tokenized asset, which is ordered through another endpoint.
    #[serde(deserialize_with = "text")]
    pub is_reality: String,
}

/// One row of `GET /api/v3/market/tickers`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TickerDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub last_price: String,
    #[serde(rename = "bid1Price", deserialize_with = "text")]
    pub bid_price: String,
    #[serde(rename = "ask1Price", deserialize_with = "text")]
    pub ask_price: String,
    #[serde(deserialize_with = "text")]
    pub ts: String,
}

/// `GET /api/v3/account/fee-rate`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RateDto {
    #[serde(deserialize_with = "text")]
    pub maker_fee_rate: String,
    #[serde(deserialize_with = "text")]
    pub taker_fee_rate: String,
}

/// An order, from `order-info`, the order lists and the stream.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrderDto {
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text")]
    pub client_oid: String,
    #[serde(deserialize_with = "text")]
    pub category: String,
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub price: String,
    #[serde(deserialize_with = "text")]
    pub qty: String,
    /// The quote amount of a market buy.
    #[serde(deserialize_with = "text")]
    pub amount: String,
    #[serde(deserialize_with = "text")]
    pub order_type: String,
    #[serde(deserialize_with = "text")]
    pub side: String,
    #[serde(deserialize_with = "text")]
    pub time_in_force: String,
    #[serde(deserialize_with = "text")]
    pub cum_exec_qty: String,
    #[serde(deserialize_with = "text")]
    pub cum_exec_value: String,
    #[serde(deserialize_with = "text")]
    pub avg_price: String,
    #[serde(deserialize_with = "text")]
    pub order_status: String,
    #[serde(deserialize_with = "text")]
    pub cancel_reason: String,
    #[serde(deserialize_with = "text")]
    pub created_time: String,
    #[serde(deserialize_with = "text")]
    pub updated_time: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FeeDto {
    #[serde(deserialize_with = "text")]
    pub fee_coin: String,
    #[serde(deserialize_with = "text")]
    pub fee: String,
}

/// One trade, from `GET /api/v3/trade/fills`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FillDto {
    #[serde(deserialize_with = "text")]
    pub exec_id: String,
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub side: String,
    #[serde(deserialize_with = "text")]
    pub exec_price: String,
    #[serde(deserialize_with = "text")]
    pub exec_qty: String,
    #[serde(deserialize_with = "list")]
    pub fee_detail: Vec<FeeDto>,
    /// `taker` or `maker`.
    #[serde(deserialize_with = "text")]
    pub trade_scope: String,
    #[serde(deserialize_with = "text")]
    pub created_time: String,
}

/// A page of orders or fills: `{"list": [...], "cursor": "..."}`.
#[derive(Debug, Deserialize)]
pub struct Paged<T> {
    #[serde(deserialize_with = "list", bound(deserialize = "T: Deserialize<'de>"))]
    pub list: Vec<T>,
    #[serde(default, deserialize_with = "text")]
    pub cursor: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_without_its_list_is_unreadable_and_a_null_one_is_empty() {
        assert!(serde_json::from_str::<Paged<OrderDto>>("{}").is_err());
        let empty: Paged<OrderDto> =
            serde_json::from_str(r#"{"list":null,"cursor":null}"#).unwrap();
        assert!(empty.list.is_empty() && empty.cursor.is_empty());
    }

    #[test]
    fn every_spelling_of_a_read_only_key_is_one() {
        let info = |perm: &str| AccountInfo {
            perm_type: perm.to_owned(),
            ..AccountInfo::default()
        };
        for perm in ["read_only", "read-only", "readonly"] {
            assert!(info(perm).read_only(), "{perm}");
        }
        for perm in ["read_and_write", "read-and-write", ""] {
            assert!(!info(perm).read_only(), "{perm}");
        }
    }

    #[test]
    fn scientific_and_absent_decimals() {
        assert_eq!(parse_decimal("1e-06"), Some(Decimal::new(1, 6)));
        assert_eq!(parse_decimal(""), None);
    }
}
