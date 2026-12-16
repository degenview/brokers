//! Bitvavo JSON shapes (the REST and WebSocket specifications at `docs.bitvavo.com`, read
//! 2026-12-16; `docs/bitvavo.md` says what was observed and what was only read). Every field is
//! optional on our side: a missing or `null` field never fails a whole page. Amounts and prices
//! arrive as strings and are parsed with [`parse_decimal`] at the edge; times are milliseconds
//! since the epoch, written as numbers (see [`value_ms`]).

use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::str::FromStr;

/// `"0.0001"`, `"1E-8"` or `""`/absent.
pub fn parse_decimal(text: &str) -> Option<Decimal> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Decimal::from_str(text)
        .or_else(|_| Decimal::from_scientific(text))
        .ok()
}

/// A decimal from an optional string field.
pub fn opt_decimal(text: &Option<String>) -> Option<Decimal> {
    text.as_deref().and_then(parse_decimal)
}

/// A time in milliseconds from a JSON number (or the same digits as text).
pub fn value_ms(value: &Option<Value>) -> Option<i64> {
    match value.as_ref()? {
        Value::Number(number) => number
            .as_i64()
            // A float that is a whole number of milliseconds.
            .or_else(|| number.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// One element of `GET /v2/markets`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MarketDto {
    pub market: String,
    pub status: String,
    pub base: String,
    pub quote: String,
    #[serde(rename = "minOrderInBaseAsset")]
    pub min_order_in_base: Option<String>,
    #[serde(rename = "minOrderInQuoteAsset")]
    pub min_order_in_quote: Option<String>,
    #[serde(rename = "maxOrderInBaseAsset")]
    pub max_order_in_base: Option<String>,
    #[serde(rename = "maxOrderInQuoteAsset")]
    pub max_order_in_quote: Option<String>,
    #[serde(rename = "quantityDecimals")]
    pub quantity_decimals: Option<u32>,
    #[serde(rename = "notionalDecimals")]
    pub notional_decimals: Option<u32>,
    #[serde(rename = "tickSize")]
    pub tick_size: Option<String>,
    #[serde(rename = "orderTypes")]
    pub order_types: Option<Vec<String>>,
}

/// One element of `GET /v2/balance`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BalanceDto {
    pub symbol: String,
    pub available: Option<String>,
    #[serde(rename = "inOrder")]
    pub in_order: Option<String>,
}

/// `GET /v2/account/fees`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FeesDto {
    pub tier: Option<Value>,
    pub taker: Option<String>,
    pub maker: Option<String>,
}

/// An order, as every order endpoint and the account stream carry it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OrderDto {
    #[serde(rename = "orderId")]
    pub order_id: String,
    #[serde(rename = "clientOrderId")]
    pub client_order_id: Option<String>,
    pub market: String,
    pub created: Option<Value>,
    pub updated: Option<Value>,
    pub status: String,
    pub side: String,
    #[serde(rename = "orderType")]
    pub order_type: String,
    pub amount: Option<String>,
    #[serde(rename = "amountRemaining")]
    pub amount_remaining: Option<String>,
    #[serde(rename = "amountQuote")]
    pub amount_quote: Option<String>,
    pub price: Option<String>,
    #[serde(rename = "triggerPrice")]
    pub trigger_price: Option<String>,
    #[serde(rename = "triggerAmount")]
    pub trigger_amount: Option<String>,
    #[serde(rename = "filledAmount")]
    pub filled_amount: Option<String>,
    #[serde(rename = "filledAmountQuote")]
    pub filled_amount_quote: Option<String>,
    #[serde(rename = "feePaid")]
    pub fee_paid: Option<String>,
    #[serde(rename = "feeCurrency")]
    pub fee_currency: Option<String>,
    #[serde(rename = "timeInForce")]
    pub time_in_force: Option<String>,
    #[serde(rename = "postOnly")]
    pub post_only: Option<bool>,
    #[serde(rename = "restatementReason")]
    pub restatement_reason: Option<String>,
}

/// One element of `GET /v2/trades`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TradeDto {
    pub id: String,
    #[serde(rename = "orderId")]
    pub order_id: String,
    pub market: String,
    pub timestamp: Option<Value>,
    pub side: String,
    pub amount: Option<String>,
    pub price: Option<String>,
    pub taker: Option<bool>,
    pub fee: Option<String>,
    #[serde(rename = "feeCurrency")]
    pub fee_currency: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_keep_their_digits() {
        assert_eq!(parse_decimal("150.10").unwrap().to_string(), "150.10");
        assert_eq!(parse_decimal("1E-8").unwrap().to_string(), "0.00000001");
        assert_eq!(parse_decimal(" "), None);
        assert_eq!(parse_decimal("x"), None);
    }

    #[test]
    fn times_are_numbers_or_digits_and_nothing_else() {
        assert_eq!(
            value_ms(&Some(serde_json::json!(1706100650751_i64))),
            Some(1_706_100_650_751)
        );
        assert_eq!(
            value_ms(&Some(serde_json::json!("1706100650751"))),
            Some(1_706_100_650_751)
        );
        assert_eq!(
            value_ms(&Some(serde_json::json!(1.5e12))),
            Some(1_500_000_000_000)
        );
        assert_eq!(value_ms(&Some(serde_json::json!(null))), None);
        assert_eq!(value_ms(&Some(serde_json::json!("soon"))), None);
        assert_eq!(value_ms(&None), None);
    }

    #[test]
    fn null_and_missing_fields_do_not_fail_an_order() {
        let dto: OrderDto = serde_json::from_str(
            r#"{"orderId":"a","market":"BTC-EUR","side":"buy","orderType":"limit","status":"new",
                "amount":"1","price":"100","amountQuote":null,"triggerAmount":null,"created":null}"#,
        )
        .unwrap();
        assert_eq!(dto.order_type, "limit");
        assert!(dto.amount_quote.is_none() && dto.trigger_amount.is_none());
        assert_eq!(value_ms(&dto.created), None);
    }

    #[test]
    fn a_market_is_read_as_the_service_lists_it() {
        // One element of the real `GET /v2/markets`, observed 2026-12-16.
        let dto: MarketDto = serde_json::from_str(
            r#"{"market":"BTC-EUR","status":"trading","base":"BTC","quote":"EUR","pricePrecision":null,
                "minOrderInBaseAsset":"0.00012497","minOrderInQuoteAsset":"5.00",
                "maxOrderInBaseAsset":"24993.76982287","maxOrderInQuoteAsset":"1000000000.00",
                "quantityDecimals":8,"notionalDecimals":2,"tickSize":"1.00","maxOpenOrders":400,
                "feeCategory":"A","orderTypes":["market","limit","stopLoss","stopLossLimit","takeProfit","takeProfitLimit"]}"#,
        )
        .unwrap();
        assert_eq!(dto.tick_size.as_deref(), Some("1.00"));
        assert_eq!(dto.quantity_decimals, Some(8));
        assert_eq!(dto.order_types.unwrap().len(), 6);
    }
}
