//! Alpaca JSON shapes (the Trading API's OpenAPI document, `docs.alpaca.markets/openapi`, and the
//! `alpaca-py` client, read 2026-12-14; `docs/alpaca.md` says what was observed and what was only
//! read). Every field is optional on our side: a missing or `null` field never fails a whole
//! page. Quantities and prices of the trading API arrive as strings and are parsed with
//! [`parse_decimal`] at the edge; the market-data API sends numbers (see [`number_decimal`]).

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

/// A JSON number (the market-data API sends prices as numbers) as the decimal of its shortest
/// text, never through arithmetic: `187.51` is `187.51`.
pub fn number_decimal(value: &Value) -> Option<Decimal> {
    match value {
        Value::Number(number) => parse_decimal(&number.to_string()),
        Value::String(text) => parse_decimal(text),
        _ => None,
    }
}

/// An RFC 3339 time (`2022-02-02T18:55:09.981482Z`, `2025-06-24T14:15:22-04:00`) in milliseconds
/// since the epoch. `None` when it is not one.
pub fn parse_time_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once(['T', 't', ' '])?;
    let mut ymd = date.split('-');
    let year: i64 = ymd.next()?.parse().ok()?;
    let month: i64 = ymd.next()?.parse().ok()?;
    let day: i64 = ymd.next()?.parse().ok()?;
    if ymd.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // The offset: `Z`, or `+hh:mm` / `-hh:mm`.
    let (clock, offset_minutes) = if let Some(clock) = rest.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else {
        let at = rest.rfind(['+', '-'])?;
        let (clock, zone) = rest.split_at(at);
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = zone[1..].split_once(':')?;
        let minutes_total = hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?;
        (clock, sign * minutes_total)
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut hms = whole.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next()?.parse().ok()?;
    let second: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // Milliseconds: the first three digits of the fraction, truncated.
    let mut millis_text: String = fraction.chars().take(3).collect();
    while millis_text.len() < 3 {
        millis_text.push('0');
    }
    let millis: i64 = millis_text.parse().ok()?;
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1000 + millis)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// `2022-02-02T18:55:09.981Z` for a count of milliseconds since the epoch (for a query).
pub fn format_time_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let in_day = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1000 % 60,
        in_day % 1000
    )
}

/// `GET /v2/account`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AccountDto {
    pub id: String,
    pub status: String,
    pub currency: String,
    pub cash: Option<String>,
    pub buying_power: Option<String>,
    pub trading_blocked: bool,
    pub account_blocked: bool,
    pub trade_suspended_by_user: bool,
}

/// One element of `GET /v2/assets`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AssetDto {
    pub symbol: String,
    pub name: String,
    pub class: String,
    pub exchange: String,
    pub status: String,
    pub tradable: bool,
    pub fractionable: bool,
    pub attributes: Vec<String>,
}

/// One element of `GET /v2/positions`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PositionDto {
    pub symbol: String,
    pub asset_class: String,
    pub qty: Option<String>,
    pub qty_available: Option<String>,
    pub side: String,
}

/// `GET /v2/clock`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ClockDto {
    pub is_open: bool,
}

/// An order, as every orders endpoint and the account stream carry it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OrderDto {
    pub id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub side: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub order_class: Option<String>,
    /// Whether the order opens or closes a position (`sell_to_close`, `buy_to_open`, ...).
    /// Alpaca states it on every stock order (read from a paper account).
    pub position_intent: Option<String>,
    /// The order that replaced this one (its status is then `replaced`).
    pub replaced_by: Option<String>,
    pub status: String,
    pub time_in_force: String,
    pub qty: Option<String>,
    pub notional: Option<String>,
    pub filled_qty: Option<String>,
    pub filled_avg_price: Option<String>,
    pub limit_price: Option<String>,
    pub stop_price: Option<String>,
    pub asset_class: Option<String>,
    pub created_at: Option<String>,
    pub submitted_at: Option<String>,
    pub updated_at: Option<String>,
}

/// One element of `GET /v2/account/activities/FILL`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FillDto {
    pub id: String,
    pub order_id: String,
    pub symbol: String,
    pub side: String,
    pub qty: Option<String>,
    pub price: Option<String>,
    pub transaction_time: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_with_their_fraction_and_their_offset() {
        // 2022-02-02T18:55:09.981Z
        assert_eq!(
            parse_time_ms("2022-02-02T18:55:09.981482Z"),
            Some(1_643_828_109_981)
        );
        assert_eq!(parse_time_ms("1970-01-01T00:00:00Z"), Some(0));
        // The same instant written in New York time.
        assert_eq!(
            parse_time_ms("2022-02-02T13:55:09.981-05:00"),
            Some(1_643_828_109_981)
        );
        assert_eq!(
            parse_time_ms("2025-06-24T14:15:22-04:00"),
            parse_time_ms("2025-06-24T18:15:22Z")
        );
        for bad in [
            "",
            "yesterday",
            "2022-13-02T00:00:00Z",
            "2022-02-02",
            "2022-02-02T25:00:00Z",
        ] {
            assert_eq!(parse_time_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn formatting_a_time_is_the_inverse_of_reading_it() {
        for ms in [0_i64, 1_643_828_109_981, 1_735_689_600_000, 951_782_400_000] {
            assert_eq!(parse_time_ms(&format_time_ms(ms)), Some(ms), "{ms}");
        }
        assert_eq!(
            format_time_ms(1_643_828_109_981),
            "2022-02-02T18:55:09.981Z"
        );
    }

    #[test]
    fn decimals_keep_their_digits() {
        assert_eq!(parse_decimal("150.10").unwrap().to_string(), "150.10");
        assert_eq!(parse_decimal("1E-8").unwrap().to_string(), "0.00000001");
        assert_eq!(parse_decimal(""), None);
        assert_eq!(
            number_decimal(&serde_json::json!(187.51))
                .unwrap()
                .to_string(),
            "187.51"
        );
        assert_eq!(number_decimal(&serde_json::json!(null)), None);
    }

    #[test]
    fn null_fields_do_not_fail_an_order() {
        let dto: OrderDto = serde_json::from_str(
            r#"{"id":"a","symbol":"AAPL","side":"buy","type":"limit","status":"new","time_in_force":"day",
                "qty":"1","notional":null,"limit_price":"1.00","stop_price":null,"filled_avg_price":null}"#,
        )
        .unwrap();
        assert_eq!(dto.kind, "limit");
        assert!(dto.notional.is_none() && dto.stop_price.is_none());
    }
}
