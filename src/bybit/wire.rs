//! Bybit JSON shapes (the v5 API documents, bybit-exchange/docs, read 2026-12-21; the public
//! market answers were also read from the live service). Every field of a row is optional on our
//! side: a missing field never fails a whole page, and numbers arrive as strings and are parsed
//! with [`parse_decimal`] at the edge.
//!
//! The `list` of a list answer is the one thing that is **not** optional. A reply that has no
//! `list` is not an empty list, it is a reply that said nothing; reading it as "no orders" would let
//! a lookup that failed pass for proof that an order does not exist.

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

/// Milliseconds from the text Bybit writes them in (`"1684476068369"`), or 0.
pub fn parse_ms(text: &str) -> i64 {
    text.trim().parse::<i64>().unwrap_or(0)
}

/// An identifier Bybit sends as a number in one place and as text in another.
pub fn id_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// `GET /v5/user/query-api`: what this key may do.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiKeyInfo {
    /// `0` read and write, `1` read only.
    #[serde(rename = "readOnly")]
    pub read_only: i64,
    pub permissions: Option<KeyPermissions>,
    #[serde(rename = "userID")]
    pub user_id: Value,
    /// `1` once the account has been upgraded to a unified trading account, `0` for a classic one.
    pub uta: Option<i64>,
    /// `"No VIP"`, `"VIP-1"`...
    #[serde(rename = "vipLevel")]
    pub vip_level: String,
    /// The key's expiry, when it has one (a key with no address bound expires).
    #[serde(rename = "expiredAt")]
    pub expired_at: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct KeyPermissions {
    /// `SpotTrade`.
    pub spot: Option<Vec<String>>,
    /// `AccountTransfer`, `SubMemberTransfer`, `SubMemberTransferList`, `Withdraw`.
    pub wallet: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletList {
    pub list: Vec<WalletAccount>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WalletAccount {
    /// The initial margin all the account's positions and orders use, in USD. Empty for a classic
    /// account.
    pub total_initial_margin: String,
    pub coin: Vec<CoinDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CoinDto {
    pub coin: String,
    pub wallet_balance: String,
    /// Held by open spot orders.
    pub locked: String,
    /// Available balance: only a classic account's spot wallet states it.
    pub free: String,
    /// What can be withdrawn of the coin: Bybit's own figure of what nothing else uses. It may be
    /// empty on a unified account.
    pub available_to_withdraw: String,
    /// What is borrowed of the coin.
    pub borrow_amount: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstrumentList {
    pub list: Vec<InstrumentDto>,
    #[serde(default)]
    pub next_page_cursor: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct InstrumentDto {
    pub symbol: String,
    pub base_coin: String,
    pub quote_coin: String,
    pub status: String,
    pub lot_size_filter: LotSizeFilter,
    pub price_filter: PriceFilter,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LotSizeFilter {
    /// The step of an order's size in the base coin.
    pub base_precision: String,
    /// The step of a market buy's amount in the quote coin.
    pub quote_precision: String,
    pub min_order_qty: String,
    pub max_order_qty: String,
    pub max_limit_order_qty: String,
    pub min_order_amt: String,
    pub max_order_amt: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PriceFilter {
    pub tick_size: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TickerList {
    pub list: Vec<TickerDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TickerDto {
    pub symbol: String,
    #[serde(rename = "bid1Price")]
    pub bid_price: String,
    #[serde(rename = "ask1Price")]
    pub ask_price: String,
    #[serde(rename = "lastPrice")]
    pub last_price: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderList {
    pub list: Vec<OrderDto>,
    #[serde(default)]
    pub next_page_cursor: String,
}

/// An order, from a list or from the account stream (the two spell it the same way).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrderDto {
    pub order_id: String,
    pub order_link_id: String,
    /// `spot` on the account stream, which carries every category the account trades.
    pub category: String,
    pub symbol: String,
    pub price: String,
    pub qty: String,
    pub side: String,
    pub order_status: String,
    pub order_type: String,
    pub time_in_force: String,
    pub stop_order_type: String,
    pub trigger_price: String,
    pub market_unit: String,
    pub avg_price: String,
    pub cum_exec_qty: String,
    pub cum_exec_value: String,
    pub cum_exec_fee: String,
    pub reject_reason: String,
    pub created_time: String,
    pub updated_time: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionList {
    pub list: Vec<ExecutionDto>,
    #[serde(default)]
    pub next_page_cursor: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExecutionDto {
    pub symbol: String,
    pub order_id: String,
    pub side: String,
    pub exec_id: String,
    pub exec_price: String,
    pub exec_qty: String,
    pub exec_fee: String,
    pub fee_currency: String,
    pub exec_type: String,
    pub exec_time: String,
    pub is_maker: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeList {
    pub list: Vec<FeeDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FeeDto {
    pub symbol: String,
    pub taker_fee_rate: String,
    pub maker_fee_rate: String,
}

/// What an order write answers.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AckDto {
    pub order_id: String,
    pub order_link_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_parse_plain_scientific_and_blank() {
        assert_eq!(parse_decimal("0.0000001").unwrap().to_string(), "0.0000001");
        assert_eq!(parse_decimal("1E-8").unwrap().to_string(), "0.00000001");
        assert_eq!(parse_decimal(""), None);
        assert_eq!(parse_decimal("abc"), None);
        assert_eq!(parse_ms("1684476068369"), 1_684_476_068_369);
        assert_eq!(parse_ms(""), 0);
    }

    #[test]
    fn missing_fields_default_instead_of_failing_the_page() {
        let order: OrderDto =
            serde_json::from_str(r#"{"orderId":"7","orderType":"Limit","unknownField":1}"#)
                .unwrap();
        assert_eq!(order.order_id, "7");
        assert_eq!(order.cum_exec_qty, "");
    }

    #[test]
    fn an_answer_without_its_list_is_not_an_empty_one() {
        fn refused<T: serde::de::DeserializeOwned>() {
            for text in [
                r#"{}"#,
                r#"{"nextPageCursor":""}"#,
                r#"{"list":null}"#,
                r#"{"list":{}}"#,
            ] {
                assert!(serde_json::from_str::<T>(text).is_err(), "{text}");
            }
            // The list may be empty, and Bybit's cursor may be left out.
            assert!(serde_json::from_str::<T>(r#"{"list":[]}"#).is_ok());
        }
        refused::<OrderList>();
        refused::<ExecutionList>();
        refused::<InstrumentList>();
        refused::<TickerList>();
        refused::<FeeList>();
        refused::<WalletList>();
    }

    #[test]
    fn identifiers_are_read_as_numbers_or_text() {
        assert_eq!(id_text(&serde_json::json!(13770661)), "13770661");
        assert_eq!(id_text(&serde_json::json!(" 77 ")), "77");
        assert_eq!(id_text(&Value::Null), "");
    }

    #[test]
    fn the_key_information_is_read_in_the_shape_the_documentation_gives() {
        let info: ApiKeyInfo = serde_json::from_str(
            r#"{"id":"1","readOnly":0,"permissions":{"ContractTrade":["Order"],
            "Spot":["SpotTrade"],"Wallet":["AccountTransfer"],"Exchange":[]},"userID":13770661,
            "expiredAt":"2027-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(info.read_only, 0);
        let permissions = info.permissions.unwrap();
        assert_eq!(permissions.spot, Some(vec!["SpotTrade".to_owned()]));
        assert_eq!(permissions.wallet, vec!["AccountTransfer".to_owned()]);
        assert_eq!(id_text(&info.user_id), "13770661");
    }
}
