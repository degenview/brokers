//! OKX JSON shapes (the v5 API documentation, read 2026-12-14; `docs/okx.md` says what was
//! observed and what was only read). Every field is optional on our side: a missing field never
//! fails a whole page, and every number arrives as a string and is parsed with [`parse_decimal`]
//! at the edge. A field OKX leaves empty is `""`.

use rust_decimal::Decimal;
use serde::Deserialize;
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

/// Milliseconds since the epoch, from OKX's text (`"1654084334977"`); `0` when absent or unreadable.
pub fn parse_ms(text: &str) -> i64 {
    text.trim().parse().unwrap_or(0)
}

/// `GET /api/v5/public/time`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ServerTime {
    pub ts: String,
}

/// `GET /api/v5/account/config`: what the key is and may do.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ConfigDto {
    pub uid: String,
    pub main_uid: String,
    /// 1 spot, 2 futures, 3 multi-currency margin, 4 portfolio margin.
    pub acct_lv: String,
    /// Comma separated: `read_only`, `trade`, `withdraw`.
    pub perm: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BalanceDetail {
    pub ccy: String,
    pub avail_bal: String,
    pub frozen_bal: String,
}

/// One element of `GET /api/v5/account/balance`'s `data`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BalanceDto {
    pub details: Vec<BalanceDetail>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct InstrumentDto {
    pub inst_id: String,
    pub base_ccy: String,
    pub quote_ccy: String,
    pub tick_sz: String,
    pub lot_sz: String,
    pub min_sz: String,
    pub max_lmt_sz: String,
    pub state: String,
    pub rule_type: String,
    pub open_type: String,
    pub cont_td_sw_time: String,
    /// The fee group the market's rates are listed under.
    pub group_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TickerDto {
    pub inst_id: String,
    pub last: String,
    pub ask_px: String,
    pub bid_px: String,
    pub ts: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FeeDto {
    pub level: String,
    /// The rates of USDT and USDⓈ pairs only: OKX marks these two fields deprecated, in favour of
    /// `feeGroup`. Negative is a commission paid, positive a rebate.
    pub maker: String,
    pub taker: String,
    /// Each fee group's rates; a market names its group in `groupId`.
    #[serde(rename = "feeGroup")]
    pub fee_group: Vec<FeeGroupDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FeeGroupDto {
    pub group_id: String,
    pub maker: String,
    pub taker: String,
}

/// An order, as REST lists it and as the `orders` channel pushes it. The fields that exist on one
/// side only are empty on the other.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OrderDto {
    pub inst_id: String,
    pub ord_id: String,
    pub cl_ord_id: String,
    pub ord_type: String,
    pub side: String,
    pub px: String,
    pub sz: String,
    pub state: String,
    pub tgt_ccy: String,
    pub acc_fill_sz: String,
    pub avg_px: String,
    /// The order's accumulated fee: negative is paid.
    pub fee: String,
    pub fee_ccy: String,
    pub c_time: String,
    pub u_time: String,
    pub cancel_source: String,
    /// On a push that answers an amend: the `reqId` it was sent with, how it went (`0` applied,
    /// `-1` refused, `1` refused and the order cancelled) and OKX's code and text for a refusal.
    pub req_id: String,
    pub amend_result: String,
    pub code: String,
    pub msg: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FillDto {
    pub inst_id: String,
    pub side: String,
    pub ord_id: String,
    pub trade_id: String,
    pub bill_id: String,
    pub fill_px: String,
    pub fill_sz: String,
    /// Negative is paid.
    pub fee: String,
    pub fee_ccy: String,
    /// `T` taker, `M` maker.
    pub exec_type: String,
    pub fill_time: String,
}

/// The row OKX answers a place, cancel or amend with.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AckDto {
    pub ord_id: String,
    pub cl_ord_id: String,
    pub s_code: String,
    pub s_msg: String,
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
        assert_eq!(parse_ms("1654084334977"), 1_654_084_334_977);
        assert_eq!(parse_ms(""), 0);
    }

    #[test]
    fn missing_and_unknown_fields_do_not_fail_a_row() {
        let order: OrderDto = serde_json::from_str(
            r#"{"instId":"BTC-USDT","ordId":"7","ordType":"limit","somethingNew":{"a":1}}"#,
        )
        .unwrap();
        assert_eq!(order.ord_id, "7");
        assert_eq!(order.acc_fill_sz, "");
        let ack: AckDto = serde_json::from_str(r#"{"sCode":"51008","sMsg":"nope"}"#).unwrap();
        assert_eq!(ack.s_code, "51008");
    }
}
