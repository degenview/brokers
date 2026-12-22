//! BingX's REST envelope and its errors.
//!
//! Almost every answer is `{"code": 0, "msg": "", "data": ...}` with HTTP 200, and nearly every
//! refusal is an HTTP 200 whose `code` is not 0 (read live, 2026-12-22: a wrong key, a wrong
//! method, an unknown symbol are all 200). A 2xx is not a success until the code has been read, and
//! the mapping from BingX's codes to this crate's [`ErrorKind`]s lives here and nowhere else. The
//! few HTTP-level errors arrive through the HTTP client.
//!
//! The key-permission endpoints answer with an object at the root and no envelope; those are read
//! by [`Api::read_root`].
//!
//! Two rules decide what an error means for a request that changes state:
//!
//! * Only BingX's *named refusals* (the codes decided before an order exists: bad parameters, not
//!   enough balance, a market that cannot be traded, credentials, permissions, rate limits) are
//!   reported as refusals.
//! * Anything else on a write, including a code this adapter has never seen, a timeout and a
//!   "system busy", is [`ErrorKind::OutcomeUnknown`]. The order may have been placed or cancelled.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use serde_json::Value;

use super::signer::{LISTEN_KEY_PATH, is_public};
use crate::adapter::Clock;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::scrub::Scrubber;

/// The longest BingX string that is repeated in an error.
const ECHO_LIMIT: usize = 140;
/// How long a rate-limited answer that names no time asks to wait. BingX blocks the endpoint for a
/// fixed 300 seconds.
const BLOCK_MS: u64 = 300_000;
/// The longest wait that is believed from BingX's text.
const MAX_WAIT_MS: u64 = 30 * 60 * 1000;

pub struct Api {
    http: HttpClient,
    clock: Arc<dyn Clock>,
    /// BingX's time minus this computer's, in milliseconds.
    offset_ms: AtomicI64,
}

impl Api {
    pub fn new(http: HttpClient, clock: Arc<dyn Clock>) -> Self {
        Self {
            http,
            clock,
            offset_ms: AtomicI64::new(0),
        }
    }

    /// Records how far this computer's clock is from BingX's.
    pub fn set_offset(&self, offset_ms: i64) {
        self.offset_ms.store(offset_ms, Ordering::SeqCst);
    }

    /// The time a request made now carries.
    pub fn timestamp_ms(&self) -> i64 {
        self.clock.now_ms() + self.offset_ms.load(Ordering::SeqCst)
    }

    pub fn scrubber(&self) -> Scrubber {
        self.http.scrubber().clone()
    }

    /// The parameters of a request in the order they are sent and signed: sorted by name, with the
    /// time added unless the path is public.
    fn parameters(&self, path: &str, query: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        if !is_public(path) {
            pairs.push(("timestamp".to_owned(), self.timestamp_ms().to_string()));
        }
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    /// A read, public or private. Repeated on a transient failure. The `data` of the answer.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.read_stamped(path, query).map(|(data, _)| data)
    }

    /// [`Api::read`] and BingX's own time on the answer, in milliseconds (0 when it sent none).
    pub fn read_stamped(&self, path: &str, query: &[(&str, &str)]) -> Result<(Value, i64)> {
        let answer = self.get(path, query)?;
        let time = answer.get("timestamp").and_then(Value::as_i64).unwrap_or(0);
        self.open(&answer, false).map(|data| (data, time))
    }

    /// A read whose answer may be an object at the root with no envelope: the `data` of an
    /// enveloped answer, else the answer itself. A coded refusal is still an error.
    pub fn read_root(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let answer = self.get(path, query)?;
        if answer.get("code").is_none() {
            return Ok(answer);
        }
        let data = self.open(&answer, false)?;
        Ok(if data.is_null() { answer } else { data })
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let pairs = self.parameters(path, query);
        let pairs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        self.http
            .get(path, &pairs)
            .map_err(|error| self.refine(error))
    }

    /// A request that changes state: a form-encoded `POST`. Sent once; never repeated. The `data`
    /// of the answer.
    pub fn write(&self, path: &str, fields: &[(&str, &str)]) -> Result<Value> {
        let pairs = self.parameters(path, fields);
        let pairs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let answer = self
            .http
            .post_form(path, &pairs)
            .map_err(|error| self.refine(error))?;
        self.open(&answer, true)
    }

    /// A new listen key for the account stream. Needs the key and no signature.
    pub fn create_listen_key(&self) -> Result<String> {
        let answer = self
            .http
            .write_query("POST", LISTEN_KEY_PATH, &[])
            .map_err(|error| self.refine_listen_key(error))?;
        let key = answer
            .get("listenKey")
            .or_else(|| answer.get("data").and_then(|data| data.get("listenKey")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty());
        match key {
            Some(key) => Ok(key.to_owned()),
            None => {
                // An enveloped refusal says why; anything else is an answer that could not be read.
                if answer.get("code").is_some() {
                    self.open(&answer, false)?;
                }
                Err(BrokerError::new(
                    ErrorKind::Invalid,
                    "BingX did not give a key for the account stream.",
                ))
            }
        }
    }

    /// Asks BingX to keep a listen key valid for another hour.
    pub fn extend_listen_key(&self, key: &str) -> Result<()> {
        let answer = self
            .http
            .write_query("PUT", LISTEN_KEY_PATH, &[("listenKey", key)])
            .map_err(|error| self.refine_listen_key(error))?;
        if answer.get("code").is_some() {
            self.open(&answer, false)?;
        }
        Ok(())
    }

    /// An HTTP error put in BingX's terms. A bare 404 is not an answer about an order (a wrong
    /// path), so it is never "no such order".
    fn refine(&self, error: BrokerError) -> BrokerError {
        let refined = match (error.kind, error.code.as_deref()) {
            (ErrorKind::NotFound, None) => BrokerError {
                kind: ErrorKind::Invalid,
                user_text: "BingX could not find that.".to_owned(),
                ..error
            },
            (ErrorKind::Permission, None) => BrokerError {
                user_text: "BingX refused this computer's address or this key (HTTP 403). Its limit for this address may have been reached, or BingX may not serve this country."
                    .to_owned(),
                ..error
            },
            _ => error,
        };
        self.clean(refined)
    }

    /// BingX answers a listen-key request made with a key it does not know with a bare 404 (read
    /// live, 2026-12-22): that is the key being refused.
    fn refine_listen_key(&self, error: BrokerError) -> BrokerError {
        if error.kind == ErrorKind::NotFound && error.code.is_none() {
            return self.clean(BrokerError {
                kind: ErrorKind::Auth,
                user_text: "BingX did not accept this API key for the account stream. Check that it was copied whole and still exists."
                    .to_owned(),
                ..error
            });
        }
        self.refine(error)
    }

    /// The `data` of an answer, or the error it carries.
    fn open(&self, answer: &Value, write: bool) -> Result<Value> {
        let Some(code) = answer.get("code").and_then(code_of) else {
            return Err(if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "BingX sent a reply to the request that could not be read. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Invalid,
                    "BingX sent a reply that could not be read.",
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

    /// An error with everything that identifies a credential taken out, and BingX's text made safe.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| safe(&self.http, text);
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }
}

/// A code as BingX writes it, a number, or text holding one.
fn code_of(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// BingX's own text, made safe to repeat: no control characters, cut short, no credential.
fn safe(http: &HttpClient, text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = if cleaned.chars().count() > ECHO_LIMIT + 200 {
        cleaned.chars().take(ECHO_LIMIT + 200).collect()
    } else {
        cleaned
    };
    http.scrubber().scrub(&cut)
}

/// The text BingX sent, for a sentence: shortened, with no final full stop.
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

/// The wait a rate-limit message states: BingX writes `... (in 299s).` (read in its
/// documentation).
fn stated_wait_ms(msg: &str) -> Option<u64> {
    let (_, after) = msg.split_once("(in ")?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    let seconds: u64 = digits.parse().ok()?;
    after[digits.len()..]
        .starts_with('s')
        .then(|| seconds.saturating_mul(1000).min(MAX_WAIT_MS))
}

fn rate_limited(msg: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::RateLimited {
            retry_after_ms: Some(stated_wait_ms(msg).unwrap_or(BLOCK_MS)),
        },
        "BingX is rate limiting this account. Wait before trying again.",
    )
}

/// Codes that say the request was refused before anything was carried out: bad parameters, a price
/// or size off the market's rules, not enough balance, a market that cannot be traded.
const REFUSALS: &[i64] = &[
    100_202, 100_204, 100_400, 100_440, 100_441, 100_490, 101_402,
];

/// Codes that say BingX could not finish: the request may or may not have been carried out.
const FAULTS: &[i64] = &[100_500];

/// Codes that say the order is not there: absent, or already finished.
const NOT_FOUND: &[i64] = &[100_404];

/// What one of BingX's codes means. `write` says whether the request changes state.
pub fn classify(code: i64, msg: &str, write: bool) -> BrokerError {
    let error = classify_kind(code, msg, write);
    let detail = if msg.trim().is_empty() {
        format!("BingX said: {code}")
    } else {
        format!("BingX said: {code}: {}", echo(msg))
    };
    error.with_code(code.to_string()).with_detail(detail)
}

fn classify_kind(code: i64, msg: &str, write: bool) -> BrokerError {
    match code {
        // Credentials.
        100_413 | 100_412 => BrokerError::new(
            ErrorKind::Auth,
            "BingX does not know this API key. Check that it was copied whole, that it still exists and that it is a key of bingx.com.",
        ),
        100_001 => BrokerError::new(
            ErrorKind::Auth,
            "BingX did not accept the signature of this request. Check that the secret key belongs to this API key and was copied whole.",
        ),
        100_419 => BrokerError::new(
            ErrorKind::Auth,
            "BingX refuses this computer's IP address for this key. Add it to the key's IP list, or make the list match the address this computer uses now.",
        ),
        100_004 => BrokerError::new(
            ErrorKind::Permission,
            "This API key lacks a permission for that. In BingX's API settings enable spot trading to place orders.",
        ),
        // The clock, or (the same code, other words) a limit on pending orders.
        100_421 if msg.to_ascii_lowercase().contains("timestamp") => {
            let text =
                "BingX says this computer's clock is off. Set the clock to update automatically.";
            if write {
                BrokerError::new(ErrorKind::Rejected, format!("{text} Nothing was sent."))
            } else {
                BrokerError::new(ErrorKind::Transient, text)
            }
        }
        100_410 | 109_429 => rate_limited(msg),
        _ if NOT_FOUND.contains(&code) => BrokerError::new(
            ErrorKind::NotFound,
            "BingX says that order is not there (any more).",
        ),
        _ if FAULTS.contains(&code) => {
            if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "BingX could not say what became of the request. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Transient,
                    "BingX is busy or unavailable. Try again.",
                )
            }
        }
        _ if REFUSALS.contains(&code) || code == 100_421 => {
            let text = format!("BingX refused the request: {}.", echo(msg));
            if write {
                BrokerError::new(ErrorKind::Rejected, text)
            } else {
                BrokerError::new(ErrorKind::Invalid, text)
            }
        }
        _ if write => BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "BingX could not say what became of the request. It may have been carried out.",
        ),
        _ => BrokerError::new(ErrorKind::Invalid, "BingX refused the request."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(code: i64, write: bool) -> ErrorKind {
        classify(code, "some reason.", write).kind
    }

    #[test]
    fn credentials_permissions_and_limits_are_told_apart() {
        for code in [100_001, 100_412, 100_413, 100_419] {
            assert_eq!(kind(code, false), ErrorKind::Auth, "{code}");
            assert_eq!(kind(code, true), ErrorKind::Auth, "{code}");
        }
        assert_eq!(kind(100_004, true), ErrorKind::Permission);
        for code in [100_410, 109_429] {
            assert_eq!(
                kind(code, true),
                ErrorKind::RateLimited {
                    retry_after_ms: Some(BLOCK_MS)
                },
                "{code}"
            );
        }
    }

    #[test]
    fn a_rate_limit_waits_as_long_as_bingx_says() {
        let error = classify(
            100_410,
            "Rate limit exceeded. Please retry after 1797949790285 (in 299s).",
            false,
        );
        assert_eq!(
            error.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(299_000)
            }
        );
        // Text that does not state it is the fixed block BingX documents; nonsense is not believed.
        assert_eq!(stated_wait_ms("retry later"), None);
        assert_eq!(stated_wait_ms("(in 5 minutes)"), None);
        assert_eq!(stated_wait_ms("(in 99999999s)"), Some(MAX_WAIT_MS));
    }

    /// Only a code that says the request was refused *before* it was carried out may be a
    /// `Rejected`; an outage and a code never seen on a write may have placed the order.
    #[test]
    fn a_write_is_a_refusal_only_when_bingx_named_one() {
        for code in [
            100_202, 100_204, 100_400, 100_440, 100_441, 100_490, 101_402,
        ] {
            assert_eq!(kind(code, true), ErrorKind::Rejected, "{code}");
        }
        for code in [100_500, 999_999, 0] {
            assert_eq!(kind(code, true), ErrorKind::OutcomeUnknown, "{code}");
        }
    }

    #[test]
    fn the_clock_and_the_pending_order_limit_share_a_code() {
        let clock = classify(
            100_421,
            "Invalid or expired timestamp (serverTime: 1797949790285)",
            true,
        );
        assert_eq!(clock.kind, ErrorKind::Rejected);
        assert!(clock.to_string().contains("clock"));
        assert_eq!(
            classify(100_421, "Invalid or expired timestamp", false).kind,
            ErrorKind::Transient
        );
        let limit = classify(100_421, "LIMIT pending orders reached max (1000)", true);
        assert_eq!(limit.kind, ErrorKind::Rejected);
        assert!(!limit.to_string().contains("clock"));
    }

    #[test]
    fn a_read_that_hits_a_fault_is_worth_repeating() {
        assert_eq!(kind(100_500, false), ErrorKind::Transient);
        assert_eq!(kind(999_999, false), ErrorKind::Invalid);
        assert_eq!(kind(100_400, false), ErrorKind::Invalid);
        for write in [false, true] {
            assert_eq!(kind(100_404, write), ErrorKind::NotFound);
        }
    }

    #[test]
    fn a_refusal_carries_bingxs_reason_as_a_sentence() {
        let error = classify(100_202, "Insufficient balance", true);
        assert_eq!(
            error.to_string(),
            "BingX refused the request: Insufficient balance."
        );
        assert_eq!(error.code.as_deref(), Some("100202"));
        assert_eq!(
            classify(100_400, "", true).to_string(),
            "BingX refused the request: no reason was given."
        );
    }

    #[test]
    fn bingxs_text_is_flattened_and_cut() {
        let long = format!("a\nb\t{}", "x".repeat(500));
        let shown = echo(&long);
        assert!(!shown.contains('\n') && !shown.contains('\t'));
        assert_eq!(shown.chars().count(), ECHO_LIMIT);
    }

    #[test]
    fn no_code_is_in_two_groups() {
        let groups: [&[i64]; 3] = [REFUSALS, FAULTS, NOT_FOUND];
        let mut seen = std::collections::HashSet::new();
        for group in groups {
            for code in group {
                assert!(seen.insert(*code), "{code} is listed twice");
            }
        }
    }

    #[test]
    fn codes_are_read_as_numbers_or_text() {
        assert_eq!(code_of(&serde_json::json!(100_413)), Some(100_413));
        assert_eq!(code_of(&serde_json::json!(" 7 ")), Some(7));
        assert_eq!(code_of(&Value::Null), None);
    }
}
