//! Bitget's REST envelope and its errors.
//!
//! Every answer is `{"code": "00000", "msg": "success", "requestTime": ..., "data": ...}`. A
//! refusal carries another `code`, usually with HTTP 400 (read live, 2026-12-24: an unknown key is
//! `40037`, an unknown symbol `25100`, both 400). A 2xx is not a success until the code has been
//! read, and the mapping from Bitget's codes to this crate's [`ErrorKind`]s lives here and nowhere
//! else.
//!
//! Two rules decide what an error means for a request that changes state:
//!
//! * Only Bitget's *named refusals* (the codes decided before an order exists: bad parameters, not
//!   enough balance, a market that cannot be traded, credentials, permissions, rate limits) are
//!   reported as refusals.
//! * Anything else on a write, including a code this adapter has never seen with HTTP 200, a
//!   timeout, a reused client id and a system fault, is [`ErrorKind::OutcomeUnknown`]. The order
//!   may have been placed, changed or cancelled.

use std::sync::Arc;

use serde_json::Value;

use super::signer::BitgetSigner;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::scrub::Scrubber;

/// The longest Bitget string that is repeated in an error.
const ECHO_LIMIT: usize = 140;

pub struct Api {
    http: HttpClient,
    signer: Arc<BitgetSigner>,
}

impl Api {
    pub fn new(http: HttpClient, signer: Arc<BitgetSigner>) -> Self {
        Self { http, signer }
    }

    pub fn signer(&self) -> &BitgetSigner {
        &self.signer
    }

    pub fn scrubber(&self) -> Scrubber {
        self.http.scrubber().clone()
    }

    /// A read, public or private. Repeated on a transient failure. The `data` of the answer.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        // The query is sent, and so signed, sorted by name, as Bitget's own samples do.
        let mut pairs = query.to_vec();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        let answer = self
            .http
            .get(path, &pairs)
            .map_err(|error| self.refine(error, false))?;
        self.open(&answer, false)
    }

    /// A request that changes state: a JSON `POST`. Sent once; never repeated. The `data` of the
    /// answer.
    pub fn write(&self, path: &str, body: &Value) -> Result<Value> {
        let answer = self
            .http
            .post(path, body)
            .map_err(|error| self.refine(error, true))?;
        self.open(&answer, true)
    }

    /// An HTTP error put in Bitget's terms, when its body named one of Bitget's codes.
    fn refine(&self, error: BrokerError, write: bool) -> BrokerError {
        let refusal = matches!(
            error.kind,
            ErrorKind::Rejected | ErrorKind::Auth | ErrorKind::Permission | ErrorKind::NotFound
        );
        let known = error
            .code
            .as_deref()
            .filter(|_| refusal)
            .and_then(|code| code.parse::<i64>().ok())
            .and_then(|code| {
                // The HTTP client's detail ends with Bitget's `msg`.
                let msg = error
                    .detail
                    .split_once(": ")
                    .map_or("", |(_, message)| message);
                named(code, msg, write).map(|named| {
                    named
                        .with_code(code.to_string())
                        .with_detail(error.detail.clone())
                })
            });
        let error = match known {
            Some(known) => known,
            // Bitget sends its errors with HTTP 400, faults among them. A code this adapter does
            // not know as a refusal leaves an order's fate open, so the person does not send it
            // again while it may be live.
            None if write && error.kind == ErrorKind::Rejected => BrokerError {
                kind: ErrorKind::OutcomeUnknown,
                user_text: "Bitget answered the request with an error that does not say whether it was carried out.".to_owned(),
                ..error
            },
            // A bare 404 is not an answer about an order (a wrong path), so never "no such order".
            None if error.kind == ErrorKind::NotFound => BrokerError {
                kind: ErrorKind::Invalid,
                user_text: "Bitget could not find that.".to_owned(),
                ..error
            },
            None => error,
        };
        self.clean(error)
    }

    /// The `data` of an answer, or the error it carries.
    fn open(&self, answer: &Value, write: bool) -> Result<Value> {
        let Some(code) = answer.get("code").and_then(code_of) else {
            return Err(if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Bitget sent a reply to the request that could not be read. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Invalid,
                    "Bitget sent a reply that could not be read.",
                )
            });
        };
        if code == 0 {
            return Ok(answer.get("data").cloned().unwrap_or(Value::Null));
        }
        let message = answer
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Err(self.clean(classify(code, message, write)))
    }

    /// An error with everything that identifies a credential taken out, and Bitget's text made safe.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| safe(&self.http, text);
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }
}

/// A code as Bitget writes it, text (`"00000"`) or a number.
fn code_of(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// Bitget's own text, made safe to repeat: no control characters, cut short, no credential.
fn safe(http: &HttpClient, text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = cleaned.chars().take(ECHO_LIMIT + 200).collect();
    http.scrubber().scrub(&cut)
}

/// The text Bitget sent, for a sentence: shortened, with no final full stop.
fn echo(msg: &str) -> String {
    let flat: String = msg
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

/// Codes that say the request was refused before anything was carried out: bad parameters, a price
/// or size off the market's rules, not enough balance, a market that cannot be traded.
const REFUSALS: &[i64] = &[
    12_001, 25_100, 25_101, 25_102, 25_202, 25_203, 25_207, 25_244, 40_017, 40_034, 40_304, 40_762,
    43_012, 45_110,
];

/// Codes that say the order is not there.
const NOT_FOUND: &[i64] = &[25_204, 40_109, 40_768, 43_001];

/// Codes that say the request may or may not have been carried out: a system fault, a time-out, and
/// a client id that was already used (the first order with it may be live).
const FAULTS: &[i64] = &[25_212, 40_010, 40_015, 40_725, 45_001];

/// What one of Bitget's codes means, when this adapter knows it. `write` says whether the request
/// changes state.
fn named(code: i64, msg: &str, write: bool) -> Option<BrokerError> {
    Some(match code {
        // Credentials.
        40_001..=40_003 | 40_006 | 40_012 | 40_037 => BrokerError::new(
            ErrorKind::Auth,
            "Bitget did not accept this API key. Check the key and the passphrase, that they were copied whole and that the key still exists.",
        ),
        40_009 => BrokerError::new(
            ErrorKind::Auth,
            "Bitget did not accept the signature of this request. Check that the secret key belongs to this API key and was copied whole.",
        ),
        40_018 => BrokerError::new(
            ErrorKind::Auth,
            "Bitget refuses this computer's IP address for this key. Add it to the key's IP list, or make the list match the address this computer uses now.",
        ),
        40_014 | 40_022 | 25_013 | 25_620 | 40_710 => BrokerError::new(
            ErrorKind::Permission,
            "This API key or account lacks a permission for that. In Bitget's API settings give the key Unified account management and Unified account trade.",
        ),
        // The account is a Classic account, which the Unified API does not serve.
        25_245 | 40_084 => BrokerError::new(
            ErrorKind::Unsupported,
            "This Bitget account is a Classic account. DegenView trades with a Unified Trading Account: upgrade the account on bitget.com, then connect again.",
        ),
        // The clock.
        40_004 | 40_005 | 40_008 => {
            let text =
                "Bitget says this computer's clock is off. Set the clock to update automatically.";
            if write {
                BrokerError::new(ErrorKind::Rejected, format!("{text} Nothing was sent."))
            } else {
                BrokerError::new(ErrorKind::Transient, text)
            }
        }
        25_004 | 429 => BrokerError::new(
            ErrorKind::RateLimited {
                retry_after_ms: None,
            },
            "Bitget is rate limiting this account. Wait before trying again.",
        ),
        _ if NOT_FOUND.contains(&code) => BrokerError::new(
            ErrorKind::NotFound,
            "Bitget says that order is not there (any more).",
        ),
        _ if FAULTS.contains(&code) => {
            if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Bitget could not say what became of the request. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Transient,
                    "Bitget is busy or unavailable. Try again.",
                )
            }
        }
        _ if REFUSALS.contains(&code) => {
            let text = format!("Bitget refused the request: {}.", echo(msg));
            if write {
                BrokerError::new(ErrorKind::Rejected, text)
            } else {
                BrokerError::new(ErrorKind::Invalid, text)
            }
        }
        _ => return None,
    })
}

/// What a code in a 2xx answer means: a code this adapter does not know says nothing about what a
/// write did.
pub fn classify(code: i64, msg: &str, write: bool) -> BrokerError {
    let error = named(code, msg, write).unwrap_or_else(|| {
        if write {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Bitget could not say what became of the request. It may have been carried out.",
            )
        } else {
            BrokerError::new(ErrorKind::Invalid, "Bitget refused the request.")
        }
    });
    let detail = if msg.trim().is_empty() {
        format!("Bitget said: {code}")
    } else {
        format!("Bitget said: {code}: {}", echo(msg))
    };
    error.with_code(code.to_string()).with_detail(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(code: i64, write: bool) -> ErrorKind {
        classify(code, "some reason.", write).kind
    }

    #[test]
    fn credentials_permissions_and_limits_are_told_apart() {
        for code in [40_006, 40_009, 40_012, 40_018, 40_037] {
            assert_eq!(kind(code, false), ErrorKind::Auth, "{code}");
            assert_eq!(kind(code, true), ErrorKind::Auth, "{code}");
        }
        assert_eq!(kind(40_014, true), ErrorKind::Permission);
        assert!(matches!(kind(25_004, true), ErrorKind::RateLimited { .. }));
    }

    #[test]
    fn a_classic_account_is_told_to_upgrade() {
        let error = classify(25_245, "The account is not the unified account mode", false);
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert!(error.to_string().contains("Unified Trading Account"));
    }

    /// Only a code that says the request was refused *before* it was carried out may be a
    /// `Rejected`; a fault, a reused client id and a code never seen may have placed the order.
    #[test]
    fn a_write_is_a_refusal_only_when_bitget_named_one() {
        for code in REFUSALS {
            assert_eq!(kind(*code, true), ErrorKind::Rejected, "{code}");
        }
        for code in [25_212, 40_010, 40_725, 45_001, 999_999] {
            assert_eq!(kind(code, true), ErrorKind::OutcomeUnknown, "{code}");
        }
        assert_eq!(kind(45_001, false), ErrorKind::Transient);
        assert_eq!(kind(999_999, false), ErrorKind::Invalid);
    }

    #[test]
    fn the_clock_is_advice_and_on_a_write_a_refusal() {
        for write in [false, true] {
            assert!(classify(40_008, "", write).to_string().contains("clock"));
        }
        assert_eq!(kind(40_008, false), ErrorKind::Transient);
        assert_eq!(kind(40_008, true), ErrorKind::Rejected);
    }

    #[test]
    fn no_code_is_in_two_groups() {
        let mut seen = std::collections::HashSet::new();
        for code in REFUSALS.iter().chain(NOT_FOUND).chain(FAULTS) {
            assert!(seen.insert(*code), "{code} is listed twice");
        }
    }

    #[test]
    fn codes_are_read_as_text_or_numbers_and_the_reason_is_a_sentence() {
        assert_eq!(code_of(&serde_json::json!("00000")), Some(0));
        assert_eq!(code_of(&serde_json::json!(40_037)), Some(40_037));
        assert_eq!(code_of(&Value::Null), None);
        let error = classify(25_202, "Insufficient balance", true);
        assert_eq!(
            error.to_string(),
            "Bitget refused the request: Insufficient balance."
        );
        assert_eq!(error.code.as_deref(), Some("25202"));
    }
}
