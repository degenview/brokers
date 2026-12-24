//! Binance JSON shapes (the Spot REST and WebSocket API documents, binance-spot-api-docs, read
//! 2026-12-13). Every field is optional on our side: a missing field never fails a whole page, and
//! numbers arrive as strings and are parsed with [`parse_decimal`] at the edge.

use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::str::FromStr;

/// `"0.0001"`, `"1E-8"` or `""` (absent).
pub fn parse_decimal(text: &str) -> Option<Decimal> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Decimal::from_str(text)
        .or_else(|_| Decimal::from_scientific(text))
        .ok()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServerTime {
    pub server_time: i64,
}

/// `GET /sapi/v1/account/apiRestrictions`: what this key may do.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ApiRestrictions {
    pub enable_reading: bool,
    pub enable_withdrawals: bool,
    pub enable_internal_transfer: bool,
    pub permits_universal_transfer: bool,
    pub enable_spot_and_margin_trading: bool,
}

/// An account's commission rates, as fractions (`0.00100000` is 0.1%).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Rates {
    pub maker: String,
    pub taker: String,
    /// Added to the rate when the account buys.
    pub buyer: String,
    /// Added to the rate when the account sells.
    pub seller: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BalanceDto {
    pub asset: String,
    pub free: String,
    pub locked: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccountDto {
    pub can_trade: bool,
    pub uid: i64,
    pub account_type: String,
    pub commission_rates: Rates,
    pub balances: Vec<BalanceDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SymbolDto {
    pub symbol: String,
    pub status: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub quote_asset_precision: Option<u32>,
    pub order_types: Vec<String>,
    pub quote_order_qty_market_allowed: bool,
    pub is_spot_trading_allowed: bool,
    pub filters: Vec<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExchangeInfo {
    pub symbols: Vec<SymbolDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BookTicker {
    pub bid_price: String,
    pub ask_price: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrderDto {
    pub symbol: String,
    pub order_id: i64,
    pub client_order_id: String,
    pub price: String,
    pub orig_qty: String,
    pub executed_qty: String,
    pub orig_quote_order_qty: String,
    /// Binance's spelling.
    pub cummulative_quote_qty: String,
    pub status: String,
    pub time_in_force: String,
    #[serde(rename = "type")]
    pub order_type: String,
    pub side: String,
    pub stop_price: String,
    pub time: i64,
    pub update_time: i64,
    pub is_working: bool,
    pub transact_time: i64,
}

/// The answer to placing an order with `newOrderRespType=ACK`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PlaceResponse {
    pub symbol: String,
    pub order_id: i64,
    pub client_order_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TradeDto {
    pub symbol: String,
    pub id: Option<i64>,
    pub order_id: Option<i64>,
    pub price: String,
    pub qty: String,
    pub commission: String,
    pub commission_asset: String,
    pub time: Option<i64>,
    pub is_buyer: Option<bool>,
    pub is_maker: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_parse_plain_scientific_and_blank() {
        assert_eq!(
            parse_decimal("0.00000001").unwrap().to_string(),
            "0.00000001"
        );
        assert_eq!(parse_decimal("1E-8").unwrap().to_string(), "0.00000001");
        assert_eq!(parse_decimal(""), None);
        assert_eq!(parse_decimal("abc"), None);
    }

    #[test]
    fn missing_fields_default_instead_of_failing_the_page() {
        let order: OrderDto = serde_json::from_str(
            r#"{"symbol":"BTCUSDT","orderId":7,"type":"LIMIT","unknownField":1}"#,
        )
        .unwrap();
        assert_eq!(order.order_id, 7);
        assert_eq!(order.order_type, "LIMIT");
        assert_eq!(order.executed_qty, "");
    }
}
