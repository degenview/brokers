//! What Robinhood sends, read into Rust. Amounts arrive as strings in some answers and as numbers
//! in others, so each is read from its own text into a [`Decimal`], never through arithmetic on a
//! float.

use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::str::FromStr;

/// An amount, whether it was sent as a string or a number.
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
pub struct AccountDto {
    pub account_number: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub buying_power: Value,
    #[serde(default)]
    pub buying_power_currency: String,
    pub is_api_tradable: Option<bool>,
    #[serde(default)]
    pub fee_tier_status: Value,
    /// Backup withholding: Robinhood refuses sales until the tax status is confirmed.
    pub is_subject_to_tax_withholding: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct PairDto {
    pub symbol: String,
    pub asset_code: String,
    pub quote_code: String,
    #[serde(default)]
    pub asset_increment: Value,
    #[serde(default)]
    pub quote_increment: Value,
    #[serde(default)]
    pub max_order_size: Value,
    #[serde(default)]
    pub min_order_size: Value,
    #[serde(default)]
    pub min_order_amount: Value,
    #[serde(default)]
    pub status: String,
    pub is_api_tradable: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct HoldingDto {
    pub asset_code: String,
    #[serde(default)]
    pub total_quantity: Value,
    #[serde(default)]
    pub quantity_available_for_trading: Value,
}

/// A best price: version 2 sends `bid` and `ask`, version 1 the same with the spread in them.
#[derive(Debug, Deserialize)]
pub struct QuoteDto {
    pub symbol: String,
    #[serde(default, alias = "bid_inclusive_of_sell_spread")]
    pub bid: Value,
    #[serde(default, alias = "ask_inclusive_of_buy_spread")]
    pub ask: Value,
    #[serde(default)]
    pub timestamp: Option<String>,
    /// Version 2's estimate only: the fee as a fraction of the value traded, the fee itself, and
    /// what a market order of the asked size costs (a buy) or returns (a sale) after it.
    #[serde(default)]
    pub fee_ratio: Value,
    #[serde(default)]
    pub est_fee: Value,
    #[serde(default)]
    pub est_total_cost: Value,
    #[serde(default)]
    pub est_total_credit: Value,
}

#[derive(Debug, Deserialize)]
pub struct ExecutionDto {
    #[serde(default)]
    pub effective_price: Value,
    #[serde(default)]
    pub quantity: Value,
    #[serde(default)]
    pub timestamp: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct OrderConfigDto {
    #[serde(default)]
    pub asset_quantity: Value,
    #[serde(default)]
    pub quote_amount: Value,
    #[serde(default)]
    pub limit_price: Value,
    #[serde(default)]
    pub stop_price: Value,
    #[serde(default)]
    pub time_in_force: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct OrderDto {
    pub id: String,
    #[serde(default)]
    pub account_number: Option<String>,
    pub symbol: String,
    #[serde(default)]
    pub client_order_id: Option<String>,
    pub side: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub average_price: Value,
    #[serde(default)]
    pub filled_asset_quantity: Value,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    pub market_order_config: Option<OrderConfigDto>,
    pub limit_order_config: Option<OrderConfigDto>,
    pub stop_loss_order_config: Option<OrderConfigDto>,
    pub stop_limit_order_config: Option<OrderConfigDto>,
    #[serde(default)]
    pub executions: Option<Vec<ExecutionDto>>,
    #[serde(default)]
    pub fee_charged: Value,
}

/// Milliseconds since the Unix epoch of an ISO 8601 time (`2026-01-02T03:04:05.678-05:00`, or
/// with `Z`). `None` for anything else: a time that cannot be read is not guessed.
pub fn time_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let byte = |at: usize| text.as_bytes().get(at).copied();
    if byte(4) != Some(b'-') || byte(7) != Some(b'-') || !matches!(byte(10), Some(b'T' | b' ')) {
        return None;
    }
    let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let (hour, minute, second) = (digits(11..13)?, digits(14..16)?, digits(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let mut rest = text.get(19..)?;
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let length = fraction.bytes().take_while(u8::is_ascii_digit).count();
        let mut three: String = fraction[..length].chars().take(3).collect();
        while three.len() < 3 {
            three.push('0');
        }
        millis = three.parse().ok()?;
        rest = &fraction[length..];
    }
    let offset_minutes = match rest {
        "" | "Z" => 0,
        zone => {
            let sign = match zone.as_bytes().first() {
                Some(b'+') => 1,
                Some(b'-') => -1,
                _ => return None,
            };
            let zone = zone[1..].replace(':', "");
            if zone.len() != 4 || !zone.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            sign * (zone[..2].parse::<i64>().ok()? * 60 + zone[2..].parse::<i64>().ok()?)
        }
    };
    // Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1000 + millis)
}

/// The ISO 8601 form (`2026-01-02T03:04:05Z`) of a time in milliseconds, for a query.
pub fn iso_time(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = (shifted_month + 2) % 12 + 1;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_are_read_from_strings_and_numbers_alike() {
        let read =
            |json: &str| decimal(&serde_json::from_str(json).expect("json")).map(|d| d.to_string());
        assert_eq!(read("\"0.00010000\""), Some("0.0001".to_owned()));
        assert_eq!(read("96421.57"), Some("96421.57".to_owned()));
        assert_eq!(read("1e-8"), Some("0.00000001".to_owned()));
        for bad in ["null", "true", "\"abc\"", "{}"] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    #[test]
    fn times_go_both_ways() {
        assert_eq!(time_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(time_ms("2023-10-31T20:57:50Z"), Some(1_698_785_870_000));
        assert_eq!(
            time_ms("2023-10-31T16:57:50.123456-04:00"),
            Some(1_698_785_870_123)
        );
        assert_eq!(iso_time(1_698_785_870_123), "2023-10-31T20:57:50Z");
        assert_eq!(iso_time(0), "1970-01-01T00:00:00Z");
        for bad in ["", "yesterday", "2023-13-01T00:00:00Z", "2023-10-31"] {
            assert_eq!(time_ms(bad), None, "{bad:?}");
        }
    }
}
