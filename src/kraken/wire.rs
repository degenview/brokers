//! Kraken JSON shapes (the Spot REST OpenAPI specification and the WebSocket v2 `executions`
//! documentation, read 2026-12-13). Every field is optional on our side: a missing field never
//! fails a whole page. Amounts arrive as strings on REST and are parsed with [`parse_decimal`] at
//! the edge; the WebSocket sends them as JSON numbers, which [`quote_numbers`] keeps exact.

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::BTreeMap;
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

/// A field Kraken types as a string that may arrive as a number, or `null`, or not at all.
fn lenient_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => text,
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    })
}

/// A list of strings that may be `null`.
fn lenient_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Array(items) => items
            .into_iter()
            .map(|item| match item {
                Value::String(text) => text,
                Value::Number(number) => number.to_string(),
                _ => String::new(),
            })
            .collect(),
        _ => Vec::new(),
    })
}

/// A flag that may be `null`.
fn lenient_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(deserializer)?.as_bool().unwrap_or(false))
}

/// A number of seconds (`1688666559.8974`), as milliseconds. Not money: a float is exact enough.
fn lenient_seconds<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Number(number) => number.as_f64().unwrap_or(0.0),
        Value::String(text) => text.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    })
}

pub fn seconds_to_ms(seconds: f64) -> i64 {
    // Only finite, plausible times are kept (a malformed value is "no time").
    if seconds.is_finite() && (0.0..1.0e11).contains(&seconds) {
        // Truncated to a millisecond, which is all Kraken's microsecond timestamps are used for.
        (seconds * 1000.0).round() as i64
    } else {
        0
    }
}

/// Kraken wraps every answer as `{"error": [...], "result": ...}`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ServerTime {
    pub unixtime: i64,
}

/// `POST /0/private/GetApiKeyInfo`: what this key may do.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiKeyInfo {
    #[serde(deserialize_with = "lenient_list")]
    pub permissions: Vec<String>,
    /// The internal account number ("IIBAN") the key belongs to.
    #[serde(deserialize_with = "lenient_text")]
    pub iban: String,
    #[serde(deserialize_with = "lenient_text")]
    pub valid_until: String,
    #[serde(deserialize_with = "lenient_text")]
    pub signing_alg: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct WsToken {
    #[serde(deserialize_with = "lenient_text")]
    pub token: String,
    pub expires: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BalanceExDto {
    #[serde(deserialize_with = "lenient_text")]
    pub balance: String,
    #[serde(deserialize_with = "lenient_text")]
    pub hold_trade: String,
    #[serde(deserialize_with = "lenient_text")]
    pub credit: String,
    #[serde(deserialize_with = "lenient_text")]
    pub credit_used: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AssetPairDto {
    #[serde(deserialize_with = "lenient_text")]
    pub altname: String,
    #[serde(deserialize_with = "lenient_text")]
    pub wsname: String,
    #[serde(deserialize_with = "lenient_text")]
    pub aclass_base: String,
    #[serde(deserialize_with = "lenient_text")]
    pub base: String,
    #[serde(deserialize_with = "lenient_text")]
    pub aclass_quote: String,
    #[serde(deserialize_with = "lenient_text")]
    pub quote: String,
    #[serde(deserialize_with = "lenient_text")]
    pub execution_venue: String,
    pub pair_decimals: Option<u32>,
    pub cost_decimals: Option<u32>,
    pub lot_decimals: Option<u32>,
    #[serde(deserialize_with = "lenient_text")]
    pub ordermin: String,
    #[serde(deserialize_with = "lenient_text")]
    pub costmin: String,
    #[serde(deserialize_with = "lenient_text")]
    pub tick_size: String,
    #[serde(deserialize_with = "lenient_text")]
    pub status: String,
}

/// `[<price>, <whole lot volume>, <lot volume>]` and `[<price>, <lot volume>]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TickerDto {
    #[serde(deserialize_with = "lenient_list")]
    pub a: Vec<String>,
    #[serde(deserialize_with = "lenient_list")]
    pub b: Vec<String>,
    #[serde(deserialize_with = "lenient_list")]
    pub c: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FeeTierDto {
    #[serde(deserialize_with = "lenient_text")]
    pub fee: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TradeVolumeDto {
    #[serde(deserialize_with = "lenient_text")]
    pub currency: String,
    #[serde(deserialize_with = "lenient_text")]
    pub volume: String,
    pub fees: Option<BTreeMap<String, FeeTierDto>>,
    pub fees_maker: Option<BTreeMap<String, FeeTierDto>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct DescrDto {
    #[serde(deserialize_with = "lenient_text")]
    pub pair: String,
    #[serde(rename = "type")]
    #[serde(deserialize_with = "lenient_text")]
    pub side: String,
    #[serde(deserialize_with = "lenient_text")]
    pub ordertype: String,
    #[serde(deserialize_with = "lenient_text")]
    pub price: String,
    #[serde(deserialize_with = "lenient_text")]
    pub price2: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OrderDto {
    #[serde(deserialize_with = "lenient_text")]
    pub cl_ord_id: String,
    #[serde(deserialize_with = "lenient_text")]
    pub status: String,
    #[serde(deserialize_with = "lenient_seconds")]
    pub opentm: f64,
    #[serde(deserialize_with = "lenient_seconds")]
    pub expiretm: f64,
    #[serde(deserialize_with = "lenient_seconds")]
    pub closetm: f64,
    pub descr: DescrDto,
    #[serde(deserialize_with = "lenient_text")]
    pub time_in_force: String,
    #[serde(deserialize_with = "lenient_text")]
    pub vol: String,
    #[serde(deserialize_with = "lenient_text")]
    pub vol_exec: String,
    #[serde(deserialize_with = "lenient_text")]
    pub cost: String,
    #[serde(deserialize_with = "lenient_text")]
    pub fee: String,
    #[serde(deserialize_with = "lenient_text")]
    pub price: String,
    #[serde(deserialize_with = "lenient_text")]
    pub misc: String,
    #[serde(deserialize_with = "lenient_text")]
    pub oflags: String,
    #[serde(deserialize_with = "lenient_text")]
    pub reason: String,
    #[serde(deserialize_with = "lenient_list")]
    pub trades: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenOrdersResult {
    pub open: BTreeMap<String, OrderDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ClosedOrdersResult {
    pub closed: BTreeMap<String, OrderDto>,
    pub cursor: Option<Cursor>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Cursor {
    #[serde(deserialize_with = "lenient_text")]
    pub next: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TradeDto {
    #[serde(deserialize_with = "lenient_text")]
    pub ordertxid: String,
    #[serde(deserialize_with = "lenient_text")]
    pub pair: String,
    #[serde(deserialize_with = "lenient_seconds")]
    pub time: f64,
    #[serde(rename = "type")]
    #[serde(deserialize_with = "lenient_text")]
    pub side: String,
    #[serde(deserialize_with = "lenient_text")]
    pub price: String,
    #[serde(deserialize_with = "lenient_text")]
    pub cost: String,
    #[serde(deserialize_with = "lenient_text")]
    pub fee: String,
    #[serde(deserialize_with = "lenient_text")]
    pub vol: String,
    #[serde(deserialize_with = "lenient_bool")]
    pub maker: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TradesHistoryResult {
    pub trades: BTreeMap<String, TradeDto>,
    pub cursor: Option<Cursor>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AddOrderResult {
    #[serde(deserialize_with = "lenient_list")]
    pub txid: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CancelResult {
    pub count: i64,
    pub pending: bool,
}

/// `text` with every number outside a string put in quotes: `{"a":0.1}` becomes `{"a":"0.1"}`.
///
/// The WebSocket API sends amounts as JSON numbers (`"order_qty": 0.005`). Read as numbers they
/// become 64-bit floats and the text Kraken wrote is lost; a price or size must reach a `Decimal`
/// with the digits Kraken sent. So the numbers are quoted first and read as text. What cannot be
/// recovered is any error in the digits Kraken itself wrote.
pub fn quote_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.char_indices().peekable();
    let mut in_string = false;
    while let Some((index, c)) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                // Keep the escaped character as it is, whatever it is.
                if let Some((_, escaped)) = chars.next() {
                    out.push(escaped);
                }
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == '-' || c.is_ascii_digit() {
            let mut end = index + c.len_utf8();
            while let Some(&(next, n)) = chars.peek() {
                if matches!(n, '0'..='9' | '-' | '+' | '.' | 'e' | 'E') {
                    end = next + n.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            out.push('"');
            out.push_str(&text[index..end]);
            out.push('"');
        } else {
            // Structure, whitespace, `true`, `null`.
            out.push(c);
        }
    }
    out
}

/// A time like `2023-09-22T10:33:05.709950Z` as milliseconds since the Unix epoch.
pub fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', 't', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // The zone: `Z`, or `+hh:mm` / `-hh:mm`.
    let (clock, offset_minutes) = if let Some(clock) = time.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else {
        let split = time.rfind(['+', '-'])?;
        let (clock, zone) = time.split_at(split);
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = zone[1..].split_once(':')?;
        (
            clock,
            sign * (hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?),
        )
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut clock_parts = whole.split(':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next()?.parse().ok()?;
    let second: i64 = clock_parts.next()?.parse().ok()?;
    if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let milliseconds: i64 = format!("{fraction:0<3}")[..3].parse().ok()?;
    // Days from 1970-01-01 (the civil-from-days algorithm, inverted).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1000 + milliseconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn numbers_are_quoted_so_their_digits_survive() {
        let raw = r#"{"a":0.1,"b":[1,-2.5e-8,"7.0",true,null],"c":"x\"1","d":{"e":12345678901234567890.123456789}}"#;
        let quoted = quote_numbers(raw);
        let value: Value = serde_json::from_str(&quoted).unwrap();
        assert_eq!(value["a"], "0.1");
        assert_eq!(value["b"][0], "1");
        assert_eq!(value["b"][1], "-2.5e-8");
        assert_eq!(value["b"][2], "7.0");
        assert_eq!(value["b"][3], true);
        assert!(value["b"][4].is_null());
        assert_eq!(value["c"], "x\"1", "digits inside a string are left alone");
        assert_eq!(value["d"]["e"], "12345678901234567890.123456789");
        // Read as numbers the last one would have been a float.
        let as_float: Value = serde_json::from_str(raw).unwrap();
        assert!(as_float["d"]["e"].as_f64().is_some());
        // Strings with a backslash before the closing quote, and with multi-byte text.
        let tricky = r#"{"s":"é\\","n":3}"#;
        let value: Value = serde_json::from_str(&quote_numbers(tricky)).unwrap();
        assert_eq!(value["s"], "é\\");
        assert_eq!(value["n"], "3");
        assert_eq!(
            parse_decimal(value["n"].as_str().unwrap())
                .unwrap()
                .to_string(),
            "3"
        );
    }

    #[test]
    fn timestamps_parse_with_their_fraction_and_zone() {
        assert_eq!(
            parse_rfc3339_ms("2023-09-22T10:33:05.709950Z"),
            Some(1_695_378_785_709)
        );
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2023-09-22T12:33:05+02:00"),
            Some(1_695_378_785_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2024-02-29T00:00:00.5Z"),
            Some(1_709_164_800_500)
        );
        for bad in [
            "",
            "yesterday",
            "2023-13-01T00:00:00Z",
            "2023-09-22T25:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn seconds_become_milliseconds_and_nonsense_becomes_nothing() {
        assert_eq!(seconds_to_ms(1_688_666_559.897_4), 1_688_666_559_897);
        assert_eq!(seconds_to_ms(f64::NAN), 0);
        assert_eq!(seconds_to_ms(-1.0), 0);
    }

    #[test]
    fn a_null_where_text_is_expected_is_nothing_and_does_not_fail_the_page() {
        let order: OrderDto = serde_json::from_value(json!({
            "status": "closed", "reason": null, "refid": null, "cl_ord_id": null, "misc": null,
            "trades": null, "opentm": null, "closetm": 1688666559.8974, "vol": "1",
            "descr": {"pair": "XBTUSD", "type": "buy", "ordertype": "limit", "price": null}
        }))
        .unwrap();
        assert_eq!(order.reason, "");
        assert!(order.trades.is_empty());
        assert_eq!(order.descr.price, "");
        let trade: TradeDto = serde_json::from_value(json!({"maker": null, "fee": null})).unwrap();
        assert!(!trade.maker);
        let ticker: TickerDto =
            serde_json::from_value(json!({"a": null, "b": ["1", 2, null]})).unwrap();
        assert!(ticker.a.is_empty());
        assert_eq!(
            ticker.b,
            vec!["1".to_owned(), "2".to_owned(), String::new()]
        );
    }

    #[test]
    fn missing_fields_default_instead_of_failing_the_page() {
        let order: OrderDto = serde_json::from_value(json!({
            "status": "open", "opentm": 1688666559.8974, "unknown": 1,
            "descr": {"pair": "XBTUSD", "type": "buy", "ordertype": "limit", "price": "30010.0"}
        }))
        .unwrap();
        assert_eq!(order.descr.ordertype, "limit");
        assert_eq!(order.vol_exec, "");
        assert!(order.opentm > 1.0e9);
        let info: ApiKeyInfo =
            serde_json::from_value(json!({"valid_until": 0, "permissions": ["query-funds"]}))
                .unwrap();
        assert_eq!(info.valid_until, "0");
    }
}
