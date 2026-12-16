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
use std::sync::Arc;

use super::signer::{BitvavoSigner, is_public};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest Bitvavo string that is repeated in an error.
const ECHO_LIMIT: usize = 140;
/// Bitvavo's "the order does not exist or is no longer active".
pub const NO_SUCH_ORDER: &str = "240";
/// How long Bitvavo blocks a key that exceeded its allowance, in milliseconds: the wait when its
/// answer does not say (it says in `bitvavo-ratelimit-resetat`).
pub const BLOCK_MS: u64 = 60_000;
/// Bitvavo's header with the time its allowance comes back, in Unix milliseconds.
pub const RESET_HEADER: &str = "bitvavo-ratelimit-resetat";
/// Bitvavo's "the order does not exist or is no longer active" on a request to update or cancel:
/// not in the documentation's table, but what ccxt reports for a cancel or an edit of an order that
/// has already finished (code 233, "Order must be active (status new or partiallyFilled)").
pub const NOT_ACTIVE: &str = "233";
/// Bitvavo's codes for a rate limit: 105 is documented (the key or address is blocked until the
/// time in the reset header); 103 and 104 (too many new orders) are named by ccxt and not
/// documented, and their HTTP status is not known, so the code decides.
const RATE_LIMIT_CODES: [&str; 3] = ["103", "104", "105"];

/// The time, in Unix milliseconds, that the text of a rate-limit error says the block ends: Bitvavo
/// words code 105 as "... The ban expires at 1547630430679." (the Python and Node SDKs read it
/// from there too).
pub fn ban_expiry(text: &str) -> Option<i64> {
    let (_, after) = text.split_once("expires at ")?;
    let digits: String = after
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    // A Unix time in milliseconds has 13 digits; anything much shorter is not one.
    (digits.len() >= 12).then(|| digits.parse().ok()).flatten()
}
/// How old the measured difference between this computer's clock and Bitvavo's may be before it
/// is measured again, in milliseconds. Clocks are stepped by time sync, sleep and wake.
const CLOCK_FRESH_MS: i64 = 5 * 60 * 1000;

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
    signer: Arc<BitvavoSigner>,
}

/// A request Bitvavo refused for its time (a stamp outside the window, or one it cannot read).
/// Nothing was done: it is a matter of this computer's clock or of a slow request.
fn is_timing(error: &BrokerError) -> bool {
    error.kind == ErrorKind::Permission
        && matches!(error.code.as_deref(), Some("302" | "303" | "304"))
}

impl Api {
    /// `http` must already ask for Bitvavo's reset header (see [`Api::client`]).
    pub fn new(http: HttpClient, signer: Arc<BitvavoSigner>) -> Self {
        Self { http, signer }
    }

    /// The HTTP client of a connection: the signer's, and a rate limit that waits as long as
    /// Bitvavo says (its clock, as the signer knows it).
    pub fn client(http: HttpClient, signer: &Arc<BitvavoSigner>) -> HttpClient {
        let clock = Arc::clone(signer);
        http.with_reset_header(RESET_HEADER, BLOCK_MS, move || clock.server_now_ms())
            .with_reset_in_body(ban_expiry)
    }

    /// Measures how far this computer's clock is from Bitvavo's (the middle of the exchange
    /// against its answer), so that requests are stamped with Bitvavo's time.
    pub fn sync_clock(&self) -> Result<()> {
        let before = self.signer.local_now_ms();
        let time = self
            .http
            .get("/v2/time", &[])
            .map_err(|error| self.refine(error, Op::Read))?;
        let after = self.signer.local_now_ms();
        let server = time.get("time").and_then(Value::as_i64).ok_or_else(|| {
            BrokerError::new(ErrorKind::Invalid, "Bitvavo's time could not be read.")
        })?;
        self.signer.set_offset(server - (before + after) / 2);
        Ok(())
    }

    /// Before a signed request: measure the clock again if it was not measured lately. Failing
    /// here is no failure of the request it precedes.
    fn keep_clock(&self, path: &str) {
        if !is_public(path) && self.signer.offset_age_ms() > CLOCK_FRESH_MS {
            let _ = self.sync_clock();
        }
    }

    /// A read. Repeated on a transient failure. A refusal for its time is answered by measuring
    /// the clock again and asking once more: the request is stamped afresh, and a read changes
    /// nothing, so the second is safe.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.keep_clock(path);
        match self.http.get(path, query) {
            Err(error) if is_timing(&error) => {
                let _ = self.sync_clock();
                self.http
                    .get(path, query)
                    .map_err(|error| self.refine(error, Op::Read))
            }
            other => other.map_err(|error| self.refine(error, Op::Read)),
        }
    }

    /// `POST` a new order. Sent once.
    pub fn place(&self, path: &str, body: &Value) -> Result<Value> {
        self.keep_clock(path);
        self.http
            .post(path, body)
            .map_err(|error| self.after_write(error, Op::Place))
    }

    /// `PUT` an order. Sent once.
    pub fn change(&self, path: &str, body: &Value) -> Result<Value> {
        self.keep_clock(path);
        self.http
            .put(path, body)
            .map_err(|error| self.after_write(error, Op::Change))
    }

    /// `DELETE` an order (its market, id and operator in the query). Sent once.
    pub fn cancel(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.keep_clock(path);
        self.http
            .write_query("DELETE", path, query)
            .map_err(|error| self.after_write(error, Op::Cancel))
    }

    /// A write is never sent again, but a refusal for its time says the clock needs measuring:
    /// the next request is then right.
    fn after_write(&self, error: BrokerError, op: Op) -> BrokerError {
        if is_timing(&error) {
            let _ = self.sync_clock();
        }
        self.refine(error, op)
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
            // A rate limit, whatever status carried it. The wait is the time Bitvavo's reset
            // header gave (the shared client has made it the wait), else the time its text names,
            // else a minute.
            (kind, _) if RATE_LIMIT_CODES.contains(&code_text) => {
                let wait = match kind {
                    ErrorKind::RateLimited {
                        retry_after_ms: Some(wait),
                    } => wait,
                    _ => ban_expiry(&message)
                        .map(|at| {
                            u64::try_from(at.saturating_sub(self.signer.server_now_ms()))
                                .unwrap_or(0)
                        })
                        .unwrap_or(BLOCK_MS),
                };
                BrokerError::new(
                    ErrorKind::RateLimited {
                        retry_after_ms: Some(wait),
                    },
                    if code_text == "105" {
                        "Bitvavo is rate limiting this key (1000 points a minute). Requests wait until it allows them again."
                    } else {
                        "Bitvavo is limiting how fast orders may be made. Requests wait until it allows them again."
                    },
                )
            }
            (ErrorKind::Auth, _) => Self::auth(""),
            // 403: a key problem (3xx) or a permission.
            (ErrorKind::Permission, _) => match code_text {
                "300" | "301" | "305" | "306" | "308" | "309" => Self::auth(""),
                // A refusal for time says nothing of the key. On a read it is tried again by
                // the caller; on a write Bitvavo did nothing, and the clock has been measured
                // again.
                "302" | "303" | "304" if op.writes() => refusal(
                    "it arrived outside the time Bitvavo allows (this computer's clock may be wrong, or the connection was slow); the clock was measured again, so try once more",
                ),
                "302" | "303" | "304" => BrokerError::new(
                    ErrorKind::Transient,
                    "Bitvavo refused the request for its time (this computer's clock may be wrong, or the connection was slow). It will be tried again.",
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
            // An update or a cancel of an order that is not active (finished, or cancelled a
            // moment ago): the same answer as 240, whatever status carried it.
            (_, _) if matches!(op, Op::Cancel | Op::Change) && code_text == NOT_ACTIVE => {
                BrokerError::new(
                    ErrorKind::NotFound,
                    "Bitvavo has no such open order.".to_owned(),
                )
            }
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
                "Bitvavo is rate limiting this key (1000 points a minute). Requests wait until it allows them again.",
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
    error.kind == ErrorKind::NotFound
        && matches!(error.code.as_deref(), Some(NO_SUCH_ORDER | NOT_ACTIVE))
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
        let signer = Arc::new(BitvavoSigner::new(
            "k",
            "the-secret-value",
            Arc::new(crate::adapter::SystemClock),
        ));
        Api::new(
            HttpClient::new(
                "http://127.0.0.1:9",
                Arc::new(Nothing),
                Scrubber::new(["the-secret-value"]),
                Duration::ZERO,
                Arc::new(Direct),
            ),
            signer,
        )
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

    #[test]
    fn a_cancel_or_an_edit_of_an_order_that_is_not_active_is_the_same_answer_as_240() {
        // ccxt reports 233 "Order must be active (status new or partiallyFilled) to allow
        // updating/cancelling" for an order that has just filled or been cancelled; Bitvavo's table
        // does not list it, and which status carries it is not known, so the code decides.
        for status in [400_u16, 404, 409] {
            for op in [Op::Cancel, Op::Change] {
                let error = refined(status, NOT_ACTIVE, "Order must be active", op);
                assert_eq!(error.kind, ErrorKind::NotFound, "{status} {op:?}");
                assert!(order_is_absent(&error), "{status} {op:?}: {error:?}");
                assert_eq!(error.code.as_deref(), Some("233"));
            }
        }
        // The same code on a request to make an order is no such thing.
        let placed = refined(400, NOT_ACTIVE, "Order must be active", Op::Place);
        assert_eq!(placed.kind, ErrorKind::Rejected);
        assert!(!order_is_absent(&placed));
        // 240 is as it was.
        assert!(order_is_absent(&refined(
            404,
            NO_SUCH_ORDER,
            "gone",
            Op::Change
        )));
    }

    #[test]
    fn the_rate_limit_codes_are_rate_limits_whatever_status_carried_them() {
        // 105 is documented with 429; 103 and 104 (too many new orders) only by ccxt, with no
        // status known.
        for (status, code) in [(429_u16, "105"), (400, "103"), (400, "104"), (403, "104")] {
            for op in [Op::Read, Op::Place] {
                let error = refined(status, code, "limited", op);
                assert!(
                    matches!(
                        error.kind,
                        ErrorKind::RateLimited {
                            retry_after_ms: Some(60_000)
                        }
                    ),
                    "{status} {code} {op:?}: {error:?}"
                );
                assert_eq!(error.code.as_deref(), Some(code));
            }
        }
        assert!(
            refined(400, "104", "limited", Op::Place)
                .to_string()
                .contains("orders")
        );
    }

    #[test]
    fn a_block_whose_header_is_missing_ends_when_its_text_says() {
        let text = "Your IP or API key has been banned for not respecting the rate limit. The ban expires at 1547630430679.";
        assert_eq!(ban_expiry(text), Some(1_547_630_430_679));
        assert_eq!(ban_expiry("The ban expires at soon."), None);
        assert_eq!(ban_expiry("expires at 12"), None, "not a Unix time in ms");
        assert_eq!(ban_expiry("nothing to see"), None);
        // On a status the shared client did not make a rate limit of, the text gives the wait,
        // measured on Bitvavo's clock (the signer's, here the local one).
        let signer_now = api().signer.server_now_ms();
        let at = signer_now + 20_000;
        let message = format!("The ban expires at {at}.");
        let error = refined(400, "105", &message, Op::Read);
        let ErrorKind::RateLimited {
            retry_after_ms: Some(wait),
        } = error.kind
        else {
            panic!("{error:?}");
        };
        assert!((15_000..=20_000).contains(&wait), "{wait}");
    }
}
