//! Bybit's REST envelope and its errors.
//!
//! Every answer is `{"retCode": 0, "retMsg": "OK", "result": {...}, "retExtInfo": {}, "time": ms}`
//! and nearly every refusal is an HTTP 200 whose `retCode` is not 0. So a 2xx is not a success
//! until the code has been read, and the mapping from Bybit's codes to this crate's
//! [`ErrorKind`]s lives here and nowhere else. The few HTTP-level errors (a rejected key, an
//! address that is not allowed or has reached its limit) arrive through the HTTP client.
//!
//! Two rules decide what an error means for a request that changes state:
//!
//! * Only Bybit's *named refusals* (the order codes that are decided before an order exists: bad
//!   parameters, a price off the tick, not enough balance, credentials, permissions, rate limits)
//!   are reported as refusals.
//! * Anything else on a write, including a code this adapter has never seen, a timeout, a "being
//!   processed" answer and a duplicate client id, is [`ErrorKind::OutcomeUnknown`]. The order may
//!   have been placed, changed or cancelled.

use serde_json::Value;

use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// A `nextPageCursor` as the text to send back.
///
/// Bybit writes cursors already percent-encoded (`"page_token%3D39380%26"`, `"132766%3A2%2C132766%3A2"`
/// in its own examples), so that one can be put in a URL as it is: the official client and ccxt put
/// them there unchanged, and Bybit decodes the query once to get the cursor. This crate encodes
/// every value, so a cursor is decoded first and then encoded like anything else; encoded twice, it
/// would reach Bybit as `...%3A...` text. A `%` that does not start an escape is left alone.
pub(super) fn unquote_cursor(cursor: &str) -> String {
    let bytes = cursor.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .filter(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| cursor.to_owned())
}

/// The longest Bybit string that is repeated in an error.
const ECHO_LIMIT: usize = 140;
/// How long a rate-limited answer asks to wait. Bybit counts in one-second windows per account.
const RETRY_MS: u64 = 1_000;

pub struct Api {
    http: HttpClient,
}

impl Api {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// A read, public or private (the signer leaves public paths unsigned). Repeated on a
    /// transient failure. The `result` of the answer.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.read_stamped(path, query).map(|(result, _)| result)
    }

    /// [`Api::read`] and Bybit's own time on the answer, in milliseconds (0 when it sent none).
    pub fn read_stamped(&self, path: &str, query: &[(&str, &str)]) -> Result<(Value, i64)> {
        // The client percent-encodes every value once. A cursor already is percent-encoded text, so
        // it is decoded first: what then goes out is what Bybit wrote, encoded once.
        let query: Vec<(&str, String)> = query
            .iter()
            .map(|(key, value)| {
                let value = if *key == "cursor" {
                    unquote_cursor(value)
                } else {
                    (*value).to_owned()
                };
                (*key, value)
            })
            .collect();
        let query: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let answer = self
            .http
            .get(path, &query)
            .map_err(|error| self.refine(error))?;
        let time = answer.get("time").and_then(Value::as_i64).unwrap_or(0);
        self.open(&answer, false).map(|result| (result, time))
    }

    /// A request that changes state. Sent once; never repeated. The `result` of the answer.
    pub fn write(&self, path: &str, body: &Value) -> Result<Value> {
        let answer = self
            .http
            .post(path, body)
            .map_err(|error| self.refine(error))?;
        self.open(&answer, true)
    }

    /// An HTTP error put in Bybit's terms. A bare 404 is not an answer about an order (a wrong
    /// path, or a category the account's mode does not have), so it is never "no such order".
    fn refine(&self, error: BrokerError) -> BrokerError {
        let refined = match (error.kind, error.code.as_deref()) {
            (ErrorKind::NotFound, None) => BrokerError {
                kind: ErrorKind::Invalid,
                user_text: "Bybit could not find that. The account's mode may not offer it."
                    .to_owned(),
                ..error
            },
            (ErrorKind::Permission, None) => BrokerError {
                user_text: "Bybit refused this computer's address or this key (HTTP 403). Its address limit may have been reached, or Bybit may not serve this country."
                    .to_owned(),
                ..error
            },
            _ => error,
        };
        self.clean(refined)
    }

    /// The `result` of an answer, or the error it carries.
    fn open(&self, answer: &Value, write: bool) -> Result<Value> {
        let Some(code) = answer.get("retCode").and_then(Value::as_i64) else {
            return Err(if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Bybit sent a reply to the request that could not be read. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Invalid,
                    "Bybit sent a reply that could not be read.",
                )
            });
        };
        if code == 0 {
            return Ok(answer.get("result").cloned().unwrap_or(Value::Null));
        }
        let message = answer
            .get("retMsg")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Err(self.clean(classify(code, message, write)))
    }

    /// An error with everything that identifies a credential taken out, and Bybit's text made safe.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| safe(&self.http, text);
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }
}

/// Bybit's own text, made safe to repeat: no control characters, cut short, no credential.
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

/// The text Bybit sent, for a sentence: shortened, with no final full stop.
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

fn rate_limited() -> BrokerError {
    BrokerError::new(
        ErrorKind::RateLimited {
            retry_after_ms: Some(RETRY_MS),
        },
        "Bybit is rate limiting this account. Wait a moment.",
    )
}

/// Codes that say the request was refused before anything was carried out: bad parameters, a price
/// or size off the market's rules, not enough balance, a market that cannot be traded.
const REFUSALS: &[i64] = &[
    10001, 10008, 10020, 10024, 10027, 10028, 10029, 100028, 110004, 110007, 110012, 110017,
    110020, 110064, 110066, 110067, 110068, 110070, 170010, 170011, 170019, 170031, 170033, 170034,
    170036, 170037, 170105, 170115, 170116, 170117, 170121, 170124, 170130, 170131, 170132, 170133,
    170134, 170135, 170136, 170137, 170140, 170148, 170151, 170157, 170159, 170192, 170193, 170194,
    170197, 170198, 170201, 170202, 170203, 170204, 170206, 170210, 170217, 170218, 170221, 170224,
    170227, 170228, 170229, 170241, 170312, 170313, 170341,
];

/// Codes that say Bybit could not finish: the request may or may not have been carried out.
const FAULTS: &[i64] = &[
    10000, 10016, 40004, 110079, 170001, 170007, 170032, 170035, 170144, 170146, 170147, 170149,
    170150, 170191, 170212, 170234, 170310,
];

/// Codes that say the order is not open: absent, already filled, already cancelled.
const NOT_OPEN: &[i64] = &[110001, 110008, 110010, 170139, 170142, 170190, 170213];

/// What one of Bybit's codes means. `write` says whether the request changes state.
pub fn classify(code: i64, msg: &str, write: bool) -> BrokerError {
    let error = classify_kind(code, msg, write);
    let detail = if msg.trim().is_empty() {
        format!("Bybit said: {code}")
    } else {
        format!("Bybit said: {code}: {}", echo(msg))
    };
    error.with_code(code.to_string()).with_detail(detail)
}

fn classify_kind(code: i64, msg: &str, write: bool) -> BrokerError {
    match code {
        // Credentials.
        10003 | 10007 => BrokerError::new(
            ErrorKind::Auth,
            "Bybit does not know this API key. Check that it was copied whole, that it still exists and that it is a key of bybit.com (not a testnet, demo or regional-site key).",
        ),
        10004 => BrokerError::new(
            ErrorKind::Auth,
            "Bybit did not accept the signature of this request. Check that the secret key belongs to this API key and was copied whole.",
        ),
        // Seen in ccxt and Hummingbot's code, not in Bybit's list of codes.
        33004 => BrokerError::new(
            ErrorKind::Auth,
            "This API key has expired. Create a new one in Bybit's API settings, with an IP address bound to it so that it does not expire again.",
        ),
        10009 => BrokerError::new(
            ErrorKind::Auth,
            "Bybit has banned this computer's IP address for now. Wait and try again later.",
        ),
        10010 => BrokerError::new(
            ErrorKind::Auth,
            "Bybit refuses this computer's IP address for this key. Add it to the key's IP list, or make the list match the address this computer uses now.",
        ),
        10005 => BrokerError::new(
            ErrorKind::Permission,
            "This API key lacks a permission for that. In Bybit's API settings choose Read-Write and tick Spot Trade to place orders.",
        ),
        // Clock: checked before anything else, so a write was not carried out.
        10002 => {
            let text = "Bybit says this computer's clock is more than a few seconds off. Set the clock to update automatically.";
            if write {
                BrokerError::new(ErrorKind::Rejected, format!("{text} Nothing was sent."))
            } else {
                BrokerError::new(ErrorKind::Transient, text)
            }
        }
        // 10018 is the IP limit: in ccxt's list of codes, not in Bybit's own.
        10006 | 10018 | 170005 | 170222 => rate_limited(),
        // A reused client id: the earlier order may be this very one.
        170141 | 110072 | 110030 => {
            if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Bybit says this order's id is already in use, very likely by this very order. It is being looked up.",
                )
            } else {
                BrokerError::new(ErrorKind::Invalid, "Bybit says that id is already in use.")
            }
        }
        // The order is not open (any more, or never was).
        _ if NOT_OPEN.contains(&code) => BrokerError::new(
            ErrorKind::NotFound,
            "Bybit says that order is not open (any more).",
        ),
        // Faults. On a write the order may exist.
        _ if FAULTS.contains(&code) => {
            if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "Bybit could not say what became of the request. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Transient,
                    "Bybit is busy or unavailable. Try again.",
                )
            }
        }
        _ if REFUSALS.contains(&code) => {
            if write {
                BrokerError::new(
                    ErrorKind::Rejected,
                    format!("Bybit refused the request: {}.", echo(msg)),
                )
            } else {
                BrokerError::new(
                    ErrorKind::Invalid,
                    format!("Bybit refused the request: {}.", echo(msg)),
                )
            }
        }
        _ if write => BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Bybit could not say what became of the request. It may have been carried out.",
        ),
        _ => BrokerError::new(ErrorKind::Invalid, "Bybit refused the request."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(code: i64, write: bool) -> ErrorKind {
        classify(code, "some reason.", write).kind
    }

    #[test]
    fn a_cursor_is_unescaped_once_so_that_it_is_sent_encoded_once() {
        // Cursors as Bybit's own examples write them.
        assert_eq!(unquote_cursor("page_token%3D39380%26"), "page_token=39380&");
        assert_eq!(
            unquote_cursor("132766%3A2%2C132766%3A2"),
            "132766:2,132766:2"
        );
        // Text that is not escaped stays as it is, a lone percent sign too.
        assert_eq!(unquote_cursor("a+b/c=="), "a+b/c==");
        assert_eq!(unquote_cursor("100%"), "100%");
        assert_eq!(unquote_cursor("5%zz%+4%4"), "5%zz%+4%4");
        // Not UTF-8 once unescaped: left alone rather than corrupted.
        assert_eq!(unquote_cursor("%ff%fe"), "%ff%fe");
    }

    #[test]
    fn credentials_permissions_and_limits_are_told_apart() {
        for code in [10003, 10004, 10007, 10009, 10010, 33004] {
            assert_eq!(kind(code, false), ErrorKind::Auth, "{code}");
            assert_eq!(kind(code, true), ErrorKind::Auth, "{code}");
        }
        assert_eq!(kind(10005, true), ErrorKind::Permission);
        for code in [10006, 10018, 170005, 170222] {
            assert_eq!(
                kind(code, true),
                ErrorKind::RateLimited {
                    retry_after_ms: Some(RETRY_MS)
                },
                "{code}"
            );
        }
    }

    /// Only a code that says the request was refused *before* it was carried out may be a
    /// `Rejected`; a timeout, an outage, a "being processed" answer and a code never seen on a
    /// write may have placed the order.
    #[test]
    fn a_write_is_a_refusal_only_when_bybit_named_one() {
        for code in [
            10001, 170131, 170136, 170133, 170134, 170137, 170140, 170124, 170121, 170210, 110012,
            170217, 10002,
        ] {
            assert_eq!(kind(code, true), ErrorKind::Rejected, "{code}");
        }
        for code in [
            10000, 10016, 170001, 170007, 170035, 170146, 170147, 170149, 170150, 170212, 170310,
            40004, 170141, 110072, 999_999, 0,
        ] {
            assert_eq!(kind(code, true), ErrorKind::OutcomeUnknown, "{code}");
        }
    }

    #[test]
    fn a_read_that_hits_a_fault_is_worth_repeating() {
        for code in [10000, 10016, 170001, 10002] {
            assert_eq!(kind(code, false), ErrorKind::Transient, "{code}");
        }
        assert_eq!(kind(999_999, false), ErrorKind::Invalid);
        assert_eq!(kind(10001, false), ErrorKind::Invalid);
        for code in [170213, 110001, 170139, 170142, 170190] {
            assert_eq!(kind(code, true), ErrorKind::NotFound, "{code}");
            assert_eq!(kind(code, false), ErrorKind::NotFound, "{code}");
        }
    }

    #[test]
    fn a_refusal_carries_bybits_reason_as_a_sentence() {
        let error = classify(170131, "Balance insufficient", true);
        assert_eq!(
            error.to_string(),
            "Bybit refused the request: Balance insufficient."
        );
        assert_eq!(error.code.as_deref(), Some("170131"));
        let blank = classify(170136, "", true);
        assert_eq!(
            blank.to_string(),
            "Bybit refused the request: no reason was given."
        );
    }

    #[test]
    fn bybits_text_is_flattened_and_cut() {
        let long = format!("a\nb\t{}", "x".repeat(500));
        let shown = echo(&long);
        assert!(!shown.contains('\n') && !shown.contains('\t'));
        assert_eq!(shown.chars().count(), ECHO_LIMIT);
    }

    #[test]
    fn no_code_is_in_two_groups() {
        let groups: [&[i64]; 3] = [REFUSALS, FAULTS, NOT_OPEN];
        let mut seen = std::collections::HashSet::new();
        for group in groups {
            for code in group {
                assert!(seen.insert(*code), "{code} is listed twice");
            }
        }
    }
}
