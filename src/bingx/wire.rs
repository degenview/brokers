//! BingX JSON shapes (the spot documentation of BingX's API repository, read 2026-12-22; the public
//! market answers and the error envelopes were also read from the live service).
//!
//! BingX is loose about types: the market list sends its limits as JSON **numbers**
//! (`"tickSize": 0.01`, `"stepSize": 1e-06`), the documentation says the order fields are strings,
//! and identifiers exceed 2^53. Every scalar here is therefore read by [`text`], which takes a
//! string, a number or a boolean and keeps the text, and is parsed with [`parse_decimal`] at the
//! edge. A missing field never fails a whole page.
//!
//! The list of a list answer is the one thing that is **not** optional. An answer that has no list
//! at all is not an empty list, it is an answer that said nothing: reading it as "no orders" would
//! let a lookup that failed pass for proof that an order does not exist. An explicit `null` is an
//! empty list: that is how BingX answers a market list for a symbol it does not have (read live).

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

/// Milliseconds from the text BingX writes them in, or 0.
pub fn parse_ms(text: &str) -> i64 {
    text.trim().parse::<i64>().unwrap_or(0)
}

/// An identifier BingX sends as a number in one place and as text in another.
pub fn id_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// `GET /openApi/v1/account/apiPermissions`: what this key may do. The answer is an object at the
/// root, without BingX's usual envelope (read in the documentation; not seen with a real key).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiPermissions {
    /// `1` spot trading, `2` read, `3` futures, `4` universal transfer, `5` withdrawal, `7`
    /// internal transfer between sub-accounts.
    pub permissions: Vec<Value>,
}

impl ApiPermissions {
    pub fn has(&self, code: i64) -> bool {
        self.permissions.iter().any(|value| match value {
            Value::Number(number) => number.as_i64() == Some(code),
            Value::String(text) => text.trim().parse::<i64>().ok() == Some(code),
            _ => false,
        })
    }
}

/// `GET /openApi/v1/account/apiRestrictions`: the same permissions, as named flags. Read when
/// `apiPermissions` could not be.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ApiRestrictions {
    #[serde(deserialize_with = "text")]
    pub enable_spot_and_margin_trading: String,
    #[serde(deserialize_with = "text")]
    pub enable_withdrawals: String,
    #[serde(deserialize_with = "text")]
    pub enable_internal_transfer: String,
    #[serde(deserialize_with = "text")]
    pub permits_universal_transfer: String,
}

impl ApiRestrictions {
    fn flag(text: &str) -> bool {
        text.eq_ignore_ascii_case("true")
    }

    pub fn can_trade(&self) -> bool {
        Self::flag(&self.enable_spot_and_margin_trading)
    }

    pub fn can_transfer(&self) -> bool {
        Self::flag(&self.enable_withdrawals)
            || Self::flag(&self.enable_internal_transfer)
            || Self::flag(&self.permits_universal_transfer)
    }
}

#[derive(Debug, Deserialize)]
pub struct BalanceList {
    #[serde(deserialize_with = "list")]
    pub balances: Vec<BalanceDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BalanceDto {
    #[serde(deserialize_with = "text")]
    pub asset: String,
    #[serde(deserialize_with = "text")]
    pub free: String,
    #[serde(deserialize_with = "text")]
    pub locked: String,
}

/// One row of the market list.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SymbolDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub min_qty: String,
    #[serde(deserialize_with = "text")]
    pub max_qty: String,
    #[serde(deserialize_with = "text")]
    pub min_notional: String,
    #[serde(deserialize_with = "text")]
    pub max_notional: String,
    /// `-1` when there is no limit.
    #[serde(deserialize_with = "text")]
    pub max_market_notional: String,
    /// `1` online, `0` offline.
    #[serde(deserialize_with = "text")]
    pub status: String,
    #[serde(deserialize_with = "text")]
    pub tick_size: String,
    #[serde(deserialize_with = "text")]
    pub step_size: String,
    /// Whether orders placed through the API may buy / sell.
    #[serde(deserialize_with = "text")]
    pub api_state_buy: String,
    #[serde(deserialize_with = "text")]
    pub api_state_sell: String,
}

/// One row of `ticker/24hr`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TickerDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub last_price: String,
    #[serde(deserialize_with = "text")]
    pub bid_price: String,
    #[serde(deserialize_with = "text")]
    pub ask_price: String,
}

#[derive(Debug, Deserialize)]
pub struct OrderList {
    #[serde(deserialize_with = "list")]
    pub orders: Vec<OrderDto>,
}

/// An order, as the order endpoints and the account stream (once converted, see `stream`) give it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrderDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text")]
    pub client_order_id: String,
    #[serde(deserialize_with = "text")]
    pub price: String,
    #[serde(deserialize_with = "text")]
    pub orig_qty: String,
    #[serde(deserialize_with = "text")]
    pub executed_qty: String,
    /// BingX's spelling.
    #[serde(deserialize_with = "text")]
    pub cummulative_quote_qty: String,
    /// `PENDING`, `NEW`, `PARTIALLY_FILLED`, `FILLED`, `CANCELED`, `FAILED`.
    #[serde(deserialize_with = "text")]
    pub status: String,
    #[serde(rename = "type", deserialize_with = "text")]
    pub kind: String,
    /// `BUY` or `SELL`.
    #[serde(deserialize_with = "text")]
    pub side: String,
    #[serde(deserialize_with = "text")]
    pub time: String,
    #[serde(deserialize_with = "text")]
    pub update_time: String,
    #[serde(deserialize_with = "text")]
    pub transact_time: String,
    /// The amount to spend of a market buy sized in the quote asset.
    #[serde(deserialize_with = "text")]
    pub orig_quote_order_qty: String,
    #[serde(deserialize_with = "text")]
    pub stop_price: String,
}

#[derive(Debug, Deserialize)]
pub struct FillList {
    #[serde(deserialize_with = "list")]
    pub fills: Vec<FillDto>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FillDto {
    #[serde(deserialize_with = "text")]
    pub symbol: String,
    #[serde(deserialize_with = "text")]
    pub id: String,
    #[serde(deserialize_with = "text")]
    pub order_id: String,
    #[serde(deserialize_with = "text")]
    pub price: String,
    #[serde(deserialize_with = "text")]
    pub qty: String,
    #[serde(deserialize_with = "text")]
    pub commission: String,
    #[serde(deserialize_with = "text")]
    pub commission_asset: String,
    #[serde(deserialize_with = "text")]
    pub time: String,
    #[serde(deserialize_with = "text")]
    pub is_buyer: String,
    #[serde(deserialize_with = "text")]
    pub is_maker: String,
}

/// `GET /openApi/spot/v1/user/commissionRate`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RateDto {
    #[serde(deserialize_with = "text")]
    pub maker_commission_rate: String,
    #[serde(deserialize_with = "text")]
    pub taker_commission_rate: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_parse_plain_scientific_and_blank() {
        assert_eq!(parse_decimal("0.0000001").unwrap().to_string(), "0.0000001");
        assert_eq!(parse_decimal("1e-06").unwrap().to_string(), "0.000001");
        assert_eq!(parse_decimal("1E-8").unwrap().to_string(), "0.00000001");
        assert_eq!(parse_decimal(""), None);
        assert_eq!(parse_decimal("abc"), None);
        assert_eq!(parse_ms("1684476068369"), 1_684_476_068_369);
        assert_eq!(parse_ms(""), 0);
    }

    #[test]
    fn numbers_strings_and_booleans_are_read_as_text() {
        let symbol: SymbolDto = serde_json::from_str(
            r#"{"symbol":"BTC-USDT","minQty":0.0001826,"stepSize":1e-06,"status":1,
                "tickSize":"0.01","apiStateBuy":true,"apiStateSell":false,"other":[1]}"#,
        )
        .unwrap();
        assert_eq!(symbol.min_qty, "0.0001826");
        assert_eq!(parse_decimal(&symbol.step_size), parse_decimal("0.000001"));
        assert_eq!(symbol.status, "1");
        assert_eq!(symbol.tick_size, "0.01");
        assert_eq!(
            (
                symbol.api_state_buy.as_str(),
                symbol.api_state_sell.as_str()
            ),
            ("true", "false")
        );
    }

    #[test]
    fn an_identifier_beyond_a_double_keeps_every_digit() {
        let order: OrderDto =
            serde_json::from_str(r#"{"orderId":1797949790285123456,"status":"NEW"}"#).unwrap();
        assert_eq!(order.order_id, "1797949790285123456");
    }

    #[test]
    fn missing_fields_default_instead_of_failing_the_page() {
        let order: OrderDto = serde_json::from_str(r#"{"orderId":"7","type":"LIMIT"}"#).unwrap();
        assert_eq!(order.order_id, "7");
        assert_eq!(order.kind, "LIMIT");
        assert_eq!(order.executed_qty, "");
    }

    #[test]
    fn an_answer_without_its_list_is_not_an_empty_one() {
        fn refused<T: serde::de::DeserializeOwned>(name: &str) {
            for text in [r#"{}"#, r#"{"total":0}"#] {
                assert!(serde_json::from_str::<T>(text).is_err(), "{name} {text}");
            }
            for text in [
                format!(r#"{{"{name}":{{}}}}"#),
                format!(r#"{{"{name}":"x"}}"#),
            ] {
                assert!(serde_json::from_str::<T>(&text).is_err(), "{text}");
            }
            // An empty list is one, and so is an explicit null (how BingX says "none" for the
            // market list).
            assert!(serde_json::from_str::<T>(&format!(r#"{{"{name}":[]}}"#)).is_ok());
            assert!(serde_json::from_str::<T>(&format!(r#"{{"{name}":null}}"#)).is_ok());
        }
        refused::<OrderList>("orders");
        refused::<FillList>("fills");
        refused::<BalanceList>("balances");
    }

    #[test]
    fn permissions_are_read_as_numbers_or_text() {
        let permissions: ApiPermissions =
            serde_json::from_str(r#"{"apiKey":"x","permissions":[1,"2"],"note":"n"}"#).unwrap();
        assert!(permissions.has(1) && permissions.has(2));
        assert!(!permissions.has(5));
        let none: ApiPermissions = serde_json::from_str("{}").unwrap();
        assert!(!none.has(1));
    }
}
