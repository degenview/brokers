//! Reading CIAPI's answers. Field names are matched in any case: its version 1 answers are
//! `PascalCase`, its version 2 ones may be `camelCase`, and public descriptions disagree on a few
//! spellings. A value that cannot be read is `None`, never a guess.

use std::str::FromStr;

use rust_decimal::Decimal;
use serde_json::Value;

use crate::time::parse_rfc3339_ms;

/// Numbers at or above this are milliseconds, below it seconds: seconds reach it in the year
/// 5138, milliseconds passed it in 1973.
const MILLIS_FROM: i64 = 100_000_000_000;

/// The value of the first of `names` that `object` holds and that is not `null`.
pub fn field<'a>(object: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let map = object.as_object()?;
    names.iter().find_map(|name| {
        map.iter()
            .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.is_null())
            .map(|(_, value)| value)
    })
}

pub fn text<'a>(object: &'a Value, names: &[&str]) -> Option<&'a str> {
    field(object, names)?.as_str().filter(|s| !s.is_empty())
}

/// A JSON number that is whole, also when written with a fraction (`401484347.0`).
fn whole(number: &serde_json::Number) -> Option<i64> {
    number.as_i64().or_else(|| {
        number
            .to_string()
            .strip_suffix(".0")
            .and_then(|digits| digits.parse().ok())
    })
}

pub fn integer(object: &Value, names: &[&str]) -> Option<i64> {
    match field(object, names)? {
        Value::Number(number) => whole(number),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

pub fn decimal(object: &Value, names: &[&str]) -> Option<Decimal> {
    let text = match field(object, names)? {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_owned(),
        _ => return None,
    };
    Decimal::from_str(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
}

/// A point in time in milliseconds. CIAPI's date format is not documented for every answer, so
/// each form it is known or described to take is read: `/Date(ms)/`, ISO 8601, a Unix number (in
/// seconds or milliseconds) and a `{"Seconds": …, "Nanos": …}` object.
pub fn time_ms(object: &Value, names: &[&str]) -> Option<i64> {
    let from_number = |n: i64| (n > 0).then(|| if n < MILLIS_FROM { n * 1000 } else { n });
    match field(object, names)? {
        Value::Number(number) => from_number(whole(number)?),
        Value::String(text) => {
            if let Some(rest) = text.trim_start_matches('\\').strip_prefix("/Date(") {
                let end = rest
                    .char_indices()
                    .find(|(at, c)| !(c.is_ascii_digit() || (*at == 0 && *c == '-')))
                    .map_or(rest.len(), |(at, _)| at);
                return rest[..end].parse::<i64>().ok().filter(|ms| *ms > 0);
            }
            parse_rfc3339_ms(text).or_else(|| from_number(text.parse().ok()?))
        }
        value @ Value::Object(_) => {
            let seconds = integer(value, &["Seconds"]).filter(|s| *s > 0)?;
            let nanos = integer(value, &["Nanos"]).unwrap_or(0);
            Some(seconds * 1000 + nanos / 1_000_000)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_whole_number_is_read_however_it_is_written() {
        let row: Value =
            serde_json::from_str(r#"{"a": 401484347, "b": 401484347.0, "c": 1.5}"#).unwrap();
        assert_eq!(integer(&row, &["a"]), Some(401_484_347));
        assert_eq!(integer(&row, &["b"]), Some(401_484_347));
        assert_eq!(integer(&row, &["c"]), None);
    }

    #[test]
    fn a_date_is_read_in_every_form_it_may_take() {
        let ms = 1_700_000_000_000_i64;
        for value in [
            json!("/Date(1700000000000)/"),
            json!("\\/Date(1700000000000+0000)\\/"),
            json!("2023-11-14T22:13:20Z"),
            json!(1_700_000_000_000_i64),
            json!(1_700_000_000_i64),
            json!("1700000000"),
            json!({"Seconds": 1_700_000_000, "Nanos": 0}),
        ] {
            assert_eq!(
                time_ms(&json!({ "At": value.clone() }), &["at"]),
                Some(ms),
                "{value}"
            );
        }
        assert_eq!(time_ms(&json!({"At": "soon"}), &["at"]), None);
        assert_eq!(time_ms(&json!({"At": 0}), &["at"]), None);
    }

    #[test]
    fn names_are_matched_in_any_case_and_in_order() {
        let object = json!({"qauantity": "2.5", "Price": null, "triggerPrice": 1.0855});
        assert_eq!(
            decimal(&object, &["Quantity", "Qauantity"]),
            Decimal::from_str("2.5").ok()
        );
        assert_eq!(
            decimal(&object, &["Price", "TriggerPrice"]),
            Decimal::from_str("1.0855").ok()
        );
    }
}
