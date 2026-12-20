//! Fusion's REST paths and errors.
//!
//! An error is an HTTP status with `{"errors": [{"code": …, "status": …, "field": …, "title":
//! …}]}`. The shared HTTP client has already turned the status into a kind; this module puts
//! Fusion's own words into the sentence, and reads the one refusal that is not one: a 422 whose
//! title says an upstream error occurred leaves the outcome of an order unknown.

use serde_json::Value;
use std::collections::HashSet;

use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest Fusion text that is repeated in an error.
const ECHO_LIMIT: usize = 200;
/// The most pages a list is followed for.
pub const MAX_PAGES: usize = 20;
/// The largest page Fusion gives.
pub const MAX_PAGE: &str = "1000";
/// The title of a 422 after which the order may or may not exist.
const UPSTREAM: &str = "upstream error";

pub const ACCOUNT: &str = "/v1/account";
pub const BALANCES: &str = "/v1/account/balances";
pub const ORDERS: &str = "/v1/account/orders";
pub const TRADES: &str = "/v1/account/trades";
pub const PAIRS: &str = "/v1/pairs";
pub const TIME: &str = "/v1/time";

pub fn book(pair: &str) -> String {
    format!("/v1/orderbook/{pair}")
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

    /// One page of a `{"data": […], "meta": …}` list, and the cursor of the next.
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
                "Bitpanda sent a list that could not be read.",
            )
        };
        let meta = answer.get("meta").ok_or_else(unreadable)?;
        // A next page that cannot be asked for is an error: the rows so far are not the list.
        let next = if meta.get("hasNextPage").and_then(Value::as_bool) == Some(true) {
            let cursor = meta.get("nextCursor").and_then(Value::as_str);
            Some(cursor.ok_or_else(unreadable)?.to_owned())
        } else {
            None
        };
        match answer.get_mut("data").map(Value::take) {
            Some(Value::Array(rows)) => Ok((rows, next)),
            _ => Err(unreadable()),
        }
    }

    /// Every row of a paged list, each once: an order that changes while the pages are read
    /// moves to the top and can be answered twice.
    pub fn list(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGES {
            let (page, next) = self.page(path, query, cursor.as_deref())?;
            rows.extend(page.into_iter().filter(|row| {
                let id = row.get("id").and_then(Value::as_str);
                id.is_none_or(|id| seen.insert(id.to_owned()))
            }));
            match next {
                Some(next) => cursor = Some(next),
                None => return Ok(rows),
            }
        }
        // A list cut short is not the list: an order would seem gone.
        Err(BrokerError::new(
            ErrorKind::Invalid,
            "Bitpanda's list is too long to read whole.",
        ))
    }

    /// `POST` of an order, sent once.
    pub fn place(&self, body: &Value) -> Result<Value> {
        self.http.post(ORDERS, body).map_err(refine)
    }

    /// `DELETE` of an order, sent once.
    pub fn cancel(&self, order: &str) -> Result<()> {
        self.http
            .delete(&format!("{ORDERS}/{order}"))
            .map(|_| ())
            .map_err(refine)
    }
}

/// Fusion's own `errors[].title`, from the reply the shared client kept in the error's detail
/// (`METHOD path -> HTTP 400: body`).
fn words_of(detail: &str) -> Option<String> {
    let body = &detail[detail.find('{')?..];
    let answer: Value = serde_json::from_str(body).ok()?;
    let words: Vec<&str> = answer
        .get("errors")?
        .as_array()?
        .iter()
        .filter_map(|error| error.get("title")?.as_str())
        .collect();
    (!words.is_empty()).then(|| words.join(" ").chars().take(ECHO_LIMIT).collect())
}

fn refine(mut error: BrokerError) -> BrokerError {
    if let (ErrorKind::Rejected, Some(words)) = (error.kind, words_of(&error.detail)) {
        if words.contains(UPSTREAM) {
            error.kind = ErrorKind::OutcomeUnknown;
            error.user_text = "Bitpanda had an error while handling the order. It may or may not \
                               have been placed."
                .to_owned();
        } else {
            error.user_text = format!("Bitpanda refused it: {words}");
        }
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(title: &str) -> BrokerError {
        BrokerError::new(ErrorKind::Rejected, "The broker refused the request.").with_detail(
            format!(
                r#"POST /v1/account/orders -> HTTP 422: {{"errors":[{{"code":"ORDER_CREATION_ERROR","status":422,"title":"{title}"}}]}}"#
            ),
        )
    }

    #[test]
    fn a_refusal_says_what_bitpanda_said() {
        let error = refine(refused("Insufficient balance"));
        assert_eq!(error.kind, ErrorKind::Rejected);
        assert_eq!(error.user_text, "Bitpanda refused it: Insufficient balance");
    }

    #[test]
    fn an_upstream_error_is_not_a_refusal() {
        let error = refine(refused("An upstream error occurred. Please try again."));
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    }
}
