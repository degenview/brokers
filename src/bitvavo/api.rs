//! Bitvavo's REST errors.
//!
//! A success is the thing itself (an object or an array); an error is an HTTP status with
//! `{"errorCode": 205, "error": "Invalid parameter: price"}`. The shared HTTP client has already
//! turned the status into a kind and kept the code; this module corrects the kind where Bitvavo's
//! own code says more (the statuses are documented at `docs.bitvavo.com/docs/errors`).
//!
//! Rules for a request that changes state:
//!
//! * Only a refusal Bitvavo names (a 400 with its code, a 403 for a key, a 409 for a market that
//!   is not trading) is reported as one: each is decided before an order exists.
//! * Anything else, including a reply that cannot be read, a 5xx, the timeout `109` ("may or may
//!   not have succeeded") and a client id that is "already used" (very likely by this very
//!   order), is [`ErrorKind::OutcomeUnknown`]. The order may have been placed.
//! * "No such order" is Bitvavo's code `240` on a request about one order. A 404 without it (a
//!   gateway, a proxy, a moved endpoint) says nothing about the order.

use serde_json::Value;

use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest Bitvavo string that is repeated in an error.
const ECHO_LIMIT: usize = 140;
/// Bitvavo's "the order does not exist or is no longer active".
pub const NO_SUCH_ORDER: &str = "240";
/// How long Bitvavo blocks a key that exceeded its allowance, in milliseconds.
const BLOCK_MS: u64 = 60_000;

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
}

impl Api {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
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

    /// `PUT` an order. Sent once.
    pub fn change(&self, path: &str, body: &Value) -> Result<Value> {
        self.http
            .put(path, body)
            .map_err(|error| self.refine(error, Op::Change))
    }

    /// `DELETE` an order (its market, id and operator in the query). Sent once.
    pub fn cancel(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.http
            .write_query("DELETE", path, query)
            .map_err(|error| self.refine(error, Op::Cancel))
    }

    /// The status and message Bitvavo sent, which the shared client wrote into the detail as
    /// `METHOD path -> HTTP 400: message`.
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

    fn auth(reason: &str) -> BrokerError {
        BrokerError::new(
            ErrorKind::Auth,
            format!(
                "Bitvavo did not accept this API key. {reason} Check that the key and the secret were copied whole and that the key is active."
            ),
        )
    }

    /// Bitvavo's own words for what a code says about a refused order, where they are plainer
    /// than its text.
    fn code_sentence(code: &str) -> Option<&'static str> {
        Some(match code {
            "210" => "the size is above the largest this market takes",
            "211" => "the price is above the highest allowed",
            "212" => "the size is below this market's minimum",
            "213" => "the price is too low",
            "216" => "the balance is insufficient",
            "217" => "the amount to spend is below this market's minimum",
            "219" => "this market is no longer listed",
            "231" => "the market is paused and only good-til-cancelled orders are taken",
            "232" => "nothing was changed",
            "234" => "a market order cannot be changed",
            "235" => "there are already 100 open orders in this market",
            "239" => {
                "an order sized in size cannot be changed to one sized in money, or the reverse"
            }
            "422" => "the price is not a multiple of this market's tick",
            "423" => "the market is halted",
            "424" => "the market only accepts cancellations now",
            "425" => "the market is in an auction",
            "426" => "the market is in an auction match",
            _ => return None,
        })
    }

    /// An HTTP error with Bitvavo's own words put right.
    fn refine(&self, error: BrokerError, op: Op) -> BrokerError {
        let (status, message) = Self::status_and_message(&error);
        let code = error.code.clone();
        let code_text = code.as_deref().unwrap_or_default();
        let refusal = |why: &str| {
            let what = match op {
                Op::Place => "the order",
                Op::Change => "the change",
                Op::Cancel => "the cancel",
                Op::Read => "the request",
            };
            BrokerError::new(
                if op.writes() {
                    ErrorKind::Rejected
                } else {
                    ErrorKind::Invalid
                },
                format!("Bitvavo refused {what}: {why}."),
            )
        };
        let sentence = |message: &str| {
            Self::code_sentence(code_text)
                .map(str::to_owned)
                .unwrap_or_else(|| echo(message))
        };
        let refined = match (error.kind, status) {
            (ErrorKind::Auth, _) => Self::auth(""),
            // 403: a key problem (3xx) or a permission.
            (ErrorKind::Permission, _) => match code_text {
                "300" | "301" | "305" | "306" | "308" | "309" => Self::auth(""),
                "302" | "303" | "304" => Self::auth(
                    "The request was refused for its time: this computer's clock may be wrong.",
                ),
                "307" => Self::auth(
                    "The key is limited to certain IP addresses, and this computer's is not one of them.",
                ),
                "310" => BrokerError::new(
                    ErrorKind::Permission,
                    "This API key cannot trade. Bitvavo needs Trade digital assets ticked on the key, for orders and for reading them.",
                ),
                "311" => BrokerError::new(
                    ErrorKind::Permission,
                    "This API key cannot view the account. Bitvavo needs View ticked on the key.",
                ),
                _ => BrokerError::new(
                    ErrorKind::Permission,
                    format!("Bitvavo does not let this key do that: {}.", echo(&message)),
                ),
            },
            // A 404 on a request about an order says the order is not there when it carries
            // Bitvavo's code; without it it says nothing either way.
            (ErrorKind::NotFound, _) if op.writes() => match code_text {
                NO_SUCH_ORDER => BrokerError::new(
                    ErrorKind::NotFound,
                    "Bitvavo has no such open order.".to_owned(),
                ),
                _ => BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Bitvavo could not say what became of the request. It may have been carried out.",
                ),
            },
            (ErrorKind::NotFound, _) => {
                BrokerError::new(ErrorKind::NotFound, "Bitvavo could not find that.")
            }
            // 409 on a write is how the shared client reports "unknown"; for Bitvavo it is the
            // market not trading, which is decided before an order exists.
            (ErrorKind::OutcomeUnknown, Some(409)) if code_text == "431" => {
                refusal("the market is not trading now (it is halted or in an auction)")
            }
            // The client id is "already used", very likely by this very order.
            (ErrorKind::Rejected, _) if op.writes() && code_text == "220" => BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Bitvavo says this order's id is already in use, very likely by this very order. It is being looked up.",
            ),
            (ErrorKind::Rejected, _) if op.writes() => refusal(&sentence(&message)),
            (ErrorKind::Rejected, _) => BrokerError::new(
                ErrorKind::Invalid,
                format!("Bitvavo refused the request: {}.", sentence(&message)),
            ),
            (ErrorKind::RateLimited { retry_after_ms }, _) => BrokerError::new(
                ErrorKind::RateLimited {
                    retry_after_ms: retry_after_ms.or(Some(BLOCK_MS)),
                },
                "Bitvavo is rate limiting this key (1000 points a minute). Wait about a minute.",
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

    /// An error with everything that identifies a credential taken out, and Bitvavo's text made
    /// safe.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| safe(&self.http, text);
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }
}

/// Bitvavo's own text, made safe to repeat: no control characters, cut short, no credential.
fn safe(http: &HttpClient, text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = cleaned.chars().take(ECHO_LIMIT + 200).collect();
    http.scrubber().scrub(&cut)
}

/// The text Bitvavo sent, for a sentence: flattened, shortened, with no final full stop.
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

/// Whether Bitvavo itself said the order does not exist.
pub fn order_is_absent(error: &BrokerError) -> bool {
    error.kind == ErrorKind::NotFound && error.code.as_deref() == Some(NO_SUCH_ORDER)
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

    fn api() -> Api {
        Api::new(HttpClient::new(
            "http://127.0.0.1:9",
            Arc::new(Nothing),
            Scrubber::new(["the-secret-value"]),
            Duration::ZERO,
            Arc::new(Direct),
        ))
    }

    /// What the shared client makes of a Bitvavo error, as `refine` receives it.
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
            .with_detail(format!("POST /v2/order -> HTTP {status}: {message}"));
        if let Some(code) = code {
            error = error.with_code(code);
        }
        error
    }

    fn refined(status: u16, code: &str, message: &str, op: Op) -> BrokerError {
        api().refine(from_client(status, Some(code), message, op.writes()), op)
    }

    #[test]
    fn a_key_bitvavo_cannot_use_is_an_authentication_error_whatever_the_reason() {
        for code in ["300", "301", "305", "306", "308", "309"] {
            let error = refined(403, code, "Your API key is not active.", Op::Read);
            assert_eq!(error.kind, ErrorKind::Auth, "{code}");
            assert_eq!(error.code.as_deref(), Some(code));
        }
        assert!(
            refined(403, "307", "ip", Op::Read)
                .to_string()
                .contains("IP addresses")
        );
        assert!(
            refined(403, "304", "late", Op::Place)
                .to_string()
                .contains("clock")
        );
        // Whatever the status, a 401 is the same.
        assert_eq!(
            api()
                .refine(from_client(401, None, "", false), Op::Read)
                .kind,
            ErrorKind::Auth
        );
    }

    #[test]
    fn a_key_without_trade_or_view_says_which_permission_it_lacks() {
        let trade = refined(403, "310", "no trade", Op::Read);
        assert_eq!(trade.kind, ErrorKind::Permission);
        assert!(
            trade.to_string().contains("Trade digital assets"),
            "{trade}"
        );
        let view = refined(403, "311", "no view", Op::Read);
        assert_eq!(view.kind, ErrorKind::Permission);
        assert!(view.to_string().contains("View"), "{view}");
        assert_eq!(
            refined(403, "318", "You must verify your account.", Op::Place).kind,
            ErrorKind::Permission
        );
    }

    #[test]
    fn a_400_on_an_order_is_a_refusal_in_bitvavos_plainer_words() {
        let error = refined(400, "216", "Insufficient balance", Op::Place);
        assert_eq!(error.kind, ErrorKind::Rejected);
        assert_eq!(
            error.to_string(),
            "Bitvavo refused the order: the balance is insufficient."
        );
        assert_eq!(error.code.as_deref(), Some("216"));
        // A code with no sentence of ours repeats Bitvavo's own.
        let other = refined(400, "205", "Invalid parameter: price", Op::Place);
        assert_eq!(
            other.to_string(),
            "Bitvavo refused the order: Invalid parameter: price."
        );
        // On a read it is not "the order".
        let read = refined(400, "205", "Invalid parameter: market", Op::Read);
        assert_eq!(read.kind, ErrorKind::Invalid);
    }

    #[test]
    fn a_reused_client_id_may_be_this_order_and_a_market_that_is_not_trading_is_a_refusal() {
        assert_eq!(
            refined(400, "220", "exists", Op::Place).kind,
            ErrorKind::OutcomeUnknown
        );
        let halted = refined(409, "431", "market halted", Op::Place);
        assert_eq!(halted.kind, ErrorKind::Rejected);
        assert!(halted.to_string().contains("not trading"), "{halted}");
        // A 409 without that code stays unknown, as the shared client left it.
        assert_eq!(
            api()
                .refine(from_client(409, None, "x", true), Op::Place)
                .kind,
            ErrorKind::OutcomeUnknown
        );
    }

    #[test]
    fn only_bitvavos_own_code_says_an_order_is_absent() {
        let absent = refined(404, NO_SUCH_ORDER, "no such order", Op::Read);
        assert!(order_is_absent(&absent), "{absent:?}");
        // A bare 404 (a gateway, a proxy) is no answer about the order.
        let bare = api().refine(from_client(404, None, "", false), Op::Read);
        assert_eq!(bare.kind, ErrorKind::NotFound);
        assert!(!order_is_absent(&bare));
        // On a write, a bare 404 may hide that the request was carried out.
        let write = api().refine(from_client(404, None, "", true), Op::Cancel);
        assert_eq!(write.kind, ErrorKind::OutcomeUnknown);
        assert_eq!(
            refined(404, NO_SUCH_ORDER, "gone", Op::Cancel).kind,
            ErrorKind::NotFound
        );
    }

    #[test]
    fn faults_and_timeouts_on_a_write_stay_unknown() {
        for (status, code) in [(500_u16, "101"), (503, "107"), (503, "109"), (502, "0")] {
            let error = refined(status, code, "failed", Op::Place);
            assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{status} {code}");
        }
        // A read is simply tried again.
        let read = api().refine(from_client(503, Some("109"), "x", false), Op::Read);
        assert_eq!(
            read.kind,
            ErrorKind::Invalid,
            "the shared client's own answer"
        );
    }

    #[test]
    fn a_rate_limit_asks_to_wait_and_the_text_is_flattened_cut_and_scrubbed() {
        let limited = refined(429, "105", "too many requests", Op::Read);
        assert!(matches!(
            limited.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(60_000)
            }
        ));
        let long = format!("a\nb\t{}", "x".repeat(500));
        assert_eq!(echo(&long).chars().count(), ECHO_LIMIT);
        let leaked = refined(400, "205", "bad the-secret-value here", Op::Place);
        assert!(!leaked.to_string().contains("the-secret-value"));
        assert!(!leaked.detail.contains("the-secret-value"));
    }
}
