//! Robinhood's REST paths and errors.
//!
//! An error is an HTTP status with `{"type": "validation_error", "errors": [{"attr": …,
//! "detail": …}]}`. The shared HTTP client has already turned the status into a kind; this module
//! puts Robinhood's own words into the sentence, and nothing more: no status is read as anything
//! the shared rules for a write do not already say.

use serde_json::Value;

use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest Robinhood text that is repeated in an error.
const ECHO_LIMIT: usize = 200;
/// The most pages a list is followed for.
pub const MAX_PAGES: usize = 20;

pub const ACCOUNTS: &str = "/api/v2/crypto/trading/accounts/";
pub const HOLDINGS: &str = "/api/v2/crypto/trading/holdings/";
pub const ORDERS: &str = "/api/v2/crypto/trading/orders/";

/// Version 1's order list, the one whose state filter can ask for partly filled orders.
pub const ORDERS_V1: &str = "/api/v1/crypto/trading/orders/";

/// Which of the two versions of the API a session trades through: version 2 for an account that
/// reports a fee tier, version 1 (a spread in the price, no fee) for one that does not, or whose
/// key is said to place orders without fee tiers only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tier {
    Fee,
    Spread,
}

impl Tier {
    pub fn pairs(self) -> &'static str {
        match self {
            Self::Fee => "/api/v2/crypto/trading/trading_pairs/",
            Self::Spread => "/api/v1/crypto/trading/trading_pairs/",
        }
    }

    pub fn best_price(self) -> &'static str {
        match self {
            Self::Fee => "/api/v2/crypto/marketdata/best_bid_ask/",
            Self::Spread => "/api/v1/crypto/marketdata/best_bid_ask/",
        }
    }

    pub fn estimate(self) -> &'static str {
        match self {
            Self::Fee => "/api/v2/crypto/trading/estimated_price/",
            Self::Spread => "/api/v1/crypto/marketdata/estimated_price/",
        }
    }

    /// The path that places an order in `account`. Version 2 names the account in the query,
    /// which is part of what is signed.
    pub fn place(self, account: &str) -> String {
        match self {
            Self::Fee => format!("{ORDERS}?account_number={account}"),
            Self::Spread => ORDERS_V1.to_owned(),
        }
    }

    pub fn cancel(self, order: &str) -> String {
        match self {
            Self::Fee => format!("{ORDERS}{order}/cancel/"),
            Self::Spread => format!("{ORDERS_V1}{order}/cancel/"),
        }
    }
}

pub struct Api {
    http: HttpClient,
}

impl Api {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// A read, repeated on a transient failure.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.http.get(path, query).map_err(refine)
    }

    /// Every row of a paged list.
    pub fn list(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let (page, next) = self.page(path, query, cursor.as_deref())?;
            rows.extend(page);
            match next {
                Some(next) => cursor = Some(next),
                None => return Ok(rows),
            }
        }
        // A list cut short is not the list: an order or a holding would seem gone.
        Err(BrokerError::new(
            ErrorKind::Invalid,
            "Robinhood's list is too long to read whole.",
        ))
    }

    /// One page of a list, and the cursor of the next.
    pub fn page(
        &self,
        path: &str,
        query: &[(&str, &str)],
        cursor: Option<&str>,
    ) -> Result<(Vec<Value>, Option<String>)> {
        let mut query = query.to_vec();
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor));
        }
        let mut answer = self.read(path, &query)?;
        let unreadable = || {
            BrokerError::new(
                ErrorKind::Invalid,
                "Robinhood sent a list that could not be read.",
            )
        };
        // A next page that cannot be asked for is an error: the rows so far are not the list.
        let next = match answer.get("next") {
            None | Some(Value::Null) => None,
            Some(next) => Some(next.as_str().and_then(cursor_of).ok_or_else(unreadable)?),
        };
        match answer.get_mut("results").map(Value::take) {
            Some(Value::Array(rows)) => Ok((rows, next)),
            _ => Err(unreadable()),
        }
    }

    /// `POST` that changes state, sent once.
    pub fn place(&self, path: &str, body: &Value) -> Result<Value> {
        self.http.post(path, body).map_err(refine)
    }

    /// `POST` with no body that changes state, sent once. Version 1 answers in plain text and
    /// version 2 with the order, so only the status is read: the order's own state says the rest.
    pub fn cancel(&self, path: &str) -> Result<()> {
        self.http.post_accepted(path).map_err(refine)
    }
}

/// The `cursor` of a `next` address, decoded: it is sent again as a parameter of our own.
fn cursor_of(next: &str) -> Option<String> {
    let query = next.split_once('?')?.1;
    let value = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("cursor="))?;
    let mut bytes = Vec::with_capacity(value.len());
    let mut rest = value.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        let decoded = (byte == b'%')
            .then(|| after.get(..2))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match decoded {
            Some(decoded) => {
                bytes.push(decoded);
                rest = &after[2..];
            }
            None => {
                bytes.push(byte);
                rest = after;
            }
        }
    }
    String::from_utf8(bytes)
        .ok()
        .filter(|cursor| !cursor.is_empty())
}

/// Robinhood's own `errors[].detail`, from the reply the shared client kept in the error's detail
/// (`METHOD path -> HTTP 400: body`).
fn words_of(detail: &str) -> Option<String> {
    let body = &detail[detail.find('{')?..];
    let answer: Value = serde_json::from_str(body).ok()?;
    let words: Vec<&str> = answer
        .get("errors")?
        .as_array()?
        .iter()
        .filter_map(|error| error.get("detail")?.as_str())
        .collect();
    (!words.is_empty()).then(|| words.join(" ").chars().take(ECHO_LIMIT).collect())
}

fn refine(mut error: BrokerError) -> BrokerError {
    if let (ErrorKind::Rejected, Some(words)) = (error.kind, words_of(&error.detail)) {
        error.user_text = format!("Robinhood refused it: {words}");
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cursor_of_the_next_page_is_read_and_decoded() {
        assert_eq!(
            cursor_of("https://trading.robinhood.com/x/?limit=2&cursor=ab%3D%3D"),
            Some("ab==".to_owned())
        );
        assert_eq!(cursor_of("https://trading.robinhood.com/x/"), None);
        assert_eq!(cursor_of("https://trading.robinhood.com/x/?cursor="), None);
    }

    #[test]
    fn a_refusal_says_what_robinhood_said() {
        let refused = BrokerError::new(ErrorKind::Rejected, "The broker refused the request.")
            .with_detail(
                r#"POST /o/ -> HTTP 400: {"type":"validation_error","errors":[{"attr":"client_order_id","detail":"Must be a valid UUID."}]}"#,
            );
        assert_eq!(
            refine(refused).user_text,
            "Robinhood refused it: Must be a valid UUID."
        );
        // An unknown outcome keeps its own sentence, whatever the body says.
        let unknown = BrokerError::new(ErrorKind::OutcomeUnknown, "Maybe.")
            .with_detail(r#"POST /o/ -> HTTP 500: {"errors":[{"detail":"x"}]}"#);
        assert_eq!(refine(unknown).user_text, "Maybe.");
    }
}
