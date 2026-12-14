//! Alpaca's REST errors.
//!
//! A success is the thing itself (an object, an array, or nothing at all for a cancel); an error is
//! an HTTP status with `{"code": 40410000, "message": "..."}`. The shared HTTP client has already
//! turned the status into a kind; this module corrects it where Alpaca's own words say more.
//!
//! Rules for a request that changes state:
//!
//! * Only a refusal Alpaca names (a 400 or 422, a 403 that says why, a 404 that names a missing
//!   asset on a new order) is reported as one: each is decided before an order exists.
//! * Anything else, including a reply that cannot be read, a 5xx, a conflict, and a client id that
//!   is "already used" (very likely by this very order), is [`ErrorKind::OutcomeUnknown`]. The
//!   order may have been placed.
//! * "No such order" is Alpaca's code `40410000` on a request about one order. A 404 without it
//!   (a gateway, a proxy, a moved endpoint) says nothing about the order.

use serde_json::Value;

use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest Alpaca string that is repeated in an error.
const ECHO_LIMIT: usize = 140;
/// Alpaca's "not found" code, which on a request about one order says the order is not there.
pub const NOT_FOUND_CODE: &str = "40410000";

/// What a request is for, which decides what its failures mean.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    /// Changes nothing.
    Read,
    Place,
    Change,
    Cancel,
}

impl Op {
    fn writes(self) -> bool {
        self != Self::Read
    }
}

pub struct Api {
    http: HttpClient,
    /// The environment's name for a person (`Alpaca`, `Alpaca Paper`).
    label: &'static str,
    live: bool,
}

impl Api {
    pub fn new(http: HttpClient, label: &'static str, live: bool) -> Self {
        Self { http, label, live }
    }

    /// A read. Repeated on a transient failure.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.http
            .get(path, query)
            .map_err(|error| self.refine(error, Op::Read))
    }

    /// `POST` a new order. Sent once.
    pub fn place(&self, path: &str, body: &Value) -> Result<Value> {
        self.http
            .post(path, body)
            .map_err(|error| self.refine(error, Op::Place))
    }

    /// `PATCH` an order. Sent once.
    pub fn change(&self, path: &str, body: &Value) -> Result<Value> {
        self.http
            .patch(path, body)
            .map_err(|error| self.refine(error, Op::Change))
    }

    /// `DELETE` an order. Sent once.
    pub fn cancel(&self, path: &str) -> Result<Value> {
        self.http
            .delete(path)
            .map_err(|error| self.refine(error, Op::Cancel))
    }

    /// The status and message Alpaca sent, which the shared client wrote into the detail as
    /// `METHOD path -> HTTP 422: message`.
    fn status_and_message(error: &BrokerError) -> (Option<u16>, String) {
        let Some((_, after)) = error.detail.split_once("-> HTTP ") else {
            return (None, String::new());
        };
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        let message = after
            .split_once(": ")
            .map_or_else(String::new, |(_, note)| note.to_owned());
        (digits.parse().ok(), message)
    }

    fn auth(&self) -> BrokerError {
        let which = if self.live {
            "the live account (a paper key does not work here)"
        } else {
            "the paper account (a live key does not work here)"
        };
        BrokerError::new(
            ErrorKind::Auth,
            format!(
                "{} did not accept this API key. Check that the key ID and the secret were copied whole, that the key was made for {which}, and that it has not been regenerated or deleted.",
                self.label
            ),
        )
    }

    /// An HTTP error with Alpaca's own words put right.
    fn refine(&self, error: BrokerError, op: Op) -> BrokerError {
        let (status, message) = Self::status_and_message(&error);
        let lower = message.to_ascii_lowercase();
        let code = error.code.clone();
        let refined = match (error.kind, status) {
            (ErrorKind::Auth, _) => self.auth(),
            // Alpaca answers a key it cannot verify with 403 and the single word "forbidden", and
            // a refusal of an order (buying power, shares, a wash trade) with 403 and a reason.
            (ErrorKind::Permission, _)
                if lower.trim_end_matches('.') == "forbidden"
                    || lower.contains("verification failed")
                    || lower.contains("unauthorized") =>
            {
                self.auth()
            }
            (ErrorKind::Permission, _) if op.writes() => self.refusal(op, &message),
            (ErrorKind::Permission, _) => BrokerError::new(
                ErrorKind::Permission,
                format!(
                    "{} does not let this key do that: {}.",
                    self.label,
                    echo(&message)
                ),
            ),
            // A 404 on a request about an order says the order is not there when it carries
            // Alpaca's code; on a new order the same code says the asset is not known, which is a
            // refusal. Without the code it says nothing either way.
            (ErrorKind::NotFound, _) if op.writes() => match (op, code.as_deref()) {
                (Op::Place, Some(NOT_FOUND_CODE)) => self.refusal(op, &message),
                (Op::Change | Op::Cancel, Some(NOT_FOUND_CODE)) => BrokerError::new(
                    ErrorKind::NotFound,
                    format!("{} has no such open order.", self.label),
                ),
                _ => BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    format!(
                        "{} could not say what became of the request. It may have been carried out.",
                        self.label
                    ),
                ),
            },
            (ErrorKind::NotFound, _) => BrokerError::new(
                ErrorKind::NotFound,
                format!("{} could not find that.", self.label),
            ),
            (ErrorKind::Rejected, _) if op.writes() => {
                // A reused client id: the earlier order may be this very one.
                if lower.contains("client_order_id")
                    && (lower.contains("unique")
                        || lower.contains("already")
                        || lower.contains("exist"))
                {
                    BrokerError::new(
                        ErrorKind::OutcomeUnknown,
                        format!(
                            "{} says this order's id is already in use, very likely by this very order. It is being looked up.",
                            self.label
                        ),
                    )
                } else {
                    self.refusal(op, &message)
                }
            }
            (ErrorKind::Rejected, _) => BrokerError::new(
                ErrorKind::Invalid,
                format!("{} refused the request: {}.", self.label, echo(&message)),
            ),
            (ErrorKind::RateLimited { retry_after_ms }, _) => BrokerError::new(
                ErrorKind::RateLimited {
                    retry_after_ms: retry_after_ms.or(Some(1_000)),
                },
                format!(
                    "{} is rate limiting this key (200 requests a minute). Wait a moment.",
                    self.label
                ),
            ),
            // Everything else is the shared client's own answer, unchanged.
            _ => return self.clean(error),
        };
        let mut refined = refined.with_detail(error.detail.clone());
        if let Some(code) = code {
            refined = refined.with_code(code);
        }
        self.clean(refined)
    }

    fn refusal(&self, op: Op, message: &str) -> BrokerError {
        let what = match op {
            Op::Place => "the order",
            Op::Change => "the change",
            Op::Cancel => "the cancel",
            Op::Read => "the request",
        };
        BrokerError::new(
            ErrorKind::Rejected,
            format!("{} refused {what}: {}.", self.label, echo(message)),
        )
    }

    /// An error with everything that identifies a credential taken out, and Alpaca's text made
    /// safe.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| safe(&self.http, text);
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }
}

/// Alpaca's own text, made safe to repeat: no control characters, cut short, no credential.
fn safe(http: &HttpClient, text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = cleaned.chars().take(ECHO_LIMIT + 200).collect();
    http.scrubber().scrub(&cut)
}

/// The text Alpaca sent, for a sentence: flattened, shortened, with no final full stop.
fn echo(message: &str) -> String {
    let flat: String = message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat: String = flat.chars().take(ECHO_LIMIT).collect();
    let flat = flat.trim().trim_end_matches('.').to_owned();
    if flat.is_empty() {
        "no reason was given".to_owned()
    } else {
        flat
    }
}

/// Whether Alpaca itself said the order does not exist.
pub fn order_is_absent(error: &BrokerError) -> bool {
    error.kind == ErrorKind::NotFound && error.code.as_deref() == Some(NOT_FOUND_CODE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{RequestParts, RequestSigner};
    use crate::net::Direct;
    use crate::scrub::Scrubber;
    use std::sync::Arc;
    use std::time::Duration;

    struct Nothing;
    impl RequestSigner for Nothing {
        fn headers(&self, _: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
            Ok(Vec::new())
        }
    }

    fn api(live: bool) -> Api {
        Api::new(
            HttpClient::new(
                "http://127.0.0.1:9",
                Arc::new(Nothing),
                Scrubber::new(["the-secret-value"]),
                Duration::ZERO,
                Arc::new(Direct),
            ),
            if live { "Alpaca" } else { "Alpaca Paper" },
            live,
        )
    }

    /// What the shared client makes of an Alpaca error, as `refine` receives it.
    fn from_client(status: u16, code: Option<&str>, message: &str, write: bool) -> BrokerError {
        let kind = match status {
            401 => ErrorKind::Auth,
            403 => ErrorKind::Permission,
            404 => ErrorKind::NotFound,
            429 => ErrorKind::RateLimited {
                retry_after_ms: None,
            },
            409 if write => ErrorKind::OutcomeUnknown,
            400 | 409 | 422 => ErrorKind::Rejected,
            500..=599 if write => ErrorKind::OutcomeUnknown,
            _ => ErrorKind::Invalid,
        };
        let mut error = BrokerError::new(kind, "x")
            .with_detail(format!("POST /v2/orders -> HTTP {status}: {message}"));
        if let Some(code) = code {
            error = error.with_code(code);
        }
        error
    }

    fn refined(status: u16, code: &str, message: &str, op: Op) -> BrokerError {
        api(true).refine(from_client(status, Some(code), message, op.writes()), op)
    }

    #[test]
    fn a_key_alpaca_cannot_verify_is_an_authentication_error_whatever_the_status() {
        for (status, message) in [
            (401, "request is not authorized"),
            (403, "forbidden."),
            (403, "access key verification failed"),
        ] {
            let error = refined(status, "40110000", message, Op::Read);
            assert_eq!(error.kind, ErrorKind::Auth, "{status} {message}");
            assert!(error.to_string().contains("live account"));
        }
        let paper = api(false).refine(from_client(401, None, "", false), Op::Read);
        assert!(paper.to_string().contains("paper account"), "{paper}");
    }

    #[test]
    fn a_403_that_says_why_is_a_refusal_of_the_order() {
        let error = refined(403, "40310000", "insufficient buying power", Op::Place);
        assert_eq!(error.kind, ErrorKind::Rejected);
        assert_eq!(
            error.to_string(),
            "Alpaca refused the order: insufficient buying power."
        );
        assert_eq!(error.code.as_deref(), Some("40310000"));
        // The same 403 on a read is a permission, not a refusal.
        assert_eq!(
            refined(403, "40310000", "no access to that", Op::Read).kind,
            ErrorKind::Permission
        );
    }

    #[test]
    fn a_422_on_an_order_is_a_refusal_but_a_reused_client_id_may_be_this_order() {
        let refusal = refined(422, "42210000", "qty must be > 0", Op::Place);
        assert_eq!(refusal.kind, ErrorKind::Rejected);
        let duplicate = refined(422, "40010001", "client_order_id must be unique", Op::Place);
        assert_eq!(duplicate.kind, ErrorKind::OutcomeUnknown);
        // A change refused because the order cannot be replaced is a refusal.
        assert_eq!(
            refined(422, "42210000", "order is not replaceable", Op::Change).kind,
            ErrorKind::Rejected
        );
    }

    #[test]
    fn only_alpacas_own_code_says_an_order_is_absent() {
        let absent = refined(404, NOT_FOUND_CODE, "order not found", Op::Read);
        assert!(order_is_absent(&absent), "{absent:?}");
        // A bare 404 (a gateway, a proxy) is no answer about the order.
        let bare = api(true).refine(from_client(404, None, "", false), Op::Read);
        assert_eq!(bare.kind, ErrorKind::NotFound);
        assert!(!order_is_absent(&bare));
        // On a write, a bare 404 may hide that the request was carried out.
        let write = api(true).refine(from_client(404, None, "", true), Op::Place);
        assert_eq!(write.kind, ErrorKind::OutcomeUnknown);
        // An unknown asset on a new order is a refusal; on a cancel it is "no such order".
        assert_eq!(
            refined(404, NOT_FOUND_CODE, "asset \"ZZZZ\" not found", Op::Place).kind,
            ErrorKind::Rejected
        );
        assert_eq!(
            refined(404, NOT_FOUND_CODE, "order not found", Op::Cancel).kind,
            ErrorKind::NotFound
        );
    }

    #[test]
    fn faults_and_conflicts_on_a_write_stay_unknown() {
        for status in [500_u16, 502, 503] {
            let error = refined(status, "50010000", "internal error", Op::Place);
            assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{status}");
        }
        assert_eq!(
            api(true)
                .refine(from_client(409, None, "conflict", true), Op::Place)
                .kind,
            ErrorKind::OutcomeUnknown,
            "a conflict on a write is the shared client's own answer, left as it is"
        );
    }

    #[test]
    fn a_rate_limit_asks_to_wait_and_the_text_is_flattened_and_cut() {
        let limited = refined(429, "42910000", "too many requests", Op::Place);
        assert!(matches!(
            limited.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(1000)
            }
        ));
        let long = format!("a\nb\t{}", "x".repeat(500));
        assert_eq!(echo(&long).chars().count(), ECHO_LIMIT);
        let leaked = refined(422, "1", "bad the-secret-value here", Op::Place);
        assert!(!leaked.to_string().contains("the-secret-value"));
        assert!(!leaked.detail.contains("the-secret-value"));
    }
}
