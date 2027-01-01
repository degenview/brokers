//! Pionex's REST envelope, its errors, its request weights and its clock.
//!
//! Every answer is `{"result": true, "data": …, "timestamp": …}` or
//! `{"result": false, "code": "…", "message": "…"}`, and a refusal comes with HTTP 200 (read live,
//! 2026-12-31). A 2xx is not a success until `result` has been read, and the mapping from Pionex's
//! codes to this crate's [`ErrorKind`]s lives here and nowhere else.
//!
//! Two rules decide what an error means for a request that changes state:
//!
//! * Only Pionex's *named refusals* (codes decided before an order exists) are refusals.
//! * Anything else on a write, a code this adapter has never seen included, is
//!   [`ErrorKind::OutcomeUnknown`]. A client id that is already taken is one of those: the order
//!   under it may be the very order that was sent.
//!
//! **Weights.** Pionex counts a weight per endpoint against 10 a second for the address and 10 for
//! the account, and answers an excess with HTTP 429 and a ban of 60 seconds that every further
//! request extends. [`Pacer`] spends half of that, every repeat of a read included, and after a 429
//! nothing is sent until the ban is over: a write says so instead of being refused by Pionex.
//!
//! **Clock.** A timestamp more than 20 seconds off is refused. Every answer carries Pionex's time,
//! so the difference is kept current by whatever was last read.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::signer::is_public;
use crate::adapter::Clock;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::scrub::Scrubber;

pub const SYMBOLS: &str = "/api/v1/common/symbols";
pub const BOOK_TICKERS: &str = "/api/v1/market/bookTickers";
pub const TICKERS: &str = "/api/v1/market/tickers";
pub const BALANCES: &str = "/api/v1/account/balances";
pub const ORDER: &str = "/api/v1/trade/order";
pub const ORDER_BY_CLIENT_ID: &str = "/api/v1/trade/orderByClientOrderId";
pub const OPEN_ORDERS: &str = "/api/v1/trade/openOrders";
pub const ALL_ORDERS: &str = "/api/v1/trade/allOrders";
pub const FILLS: &str = "/api/v1/trade/fills";
pub const FILLS_BY_ORDER: &str = "/api/v1/trade/fillsByOrderId";

/// How long Pionex bans an address or account that went over its limit.
pub const BAN_MS: u64 = 60_000;
/// The longest Pionex text that is repeated in an error.
const ECHO_LIMIT: usize = 140;
/// The weight that may be spent at once after a quiet spell: with the steady 5 a second this never
/// passes 10 in any second.
const BURST: u32 = 5;

const INVALID_TIMESTAMP: &str = "INVALID_TIMESTAMP";

/// What Pionex counts a request as.
fn weight_of(path: &str) -> u32 {
    match path {
        SYMBOLS | OPEN_ORDERS | ALL_ORDERS | FILLS | FILLS_BY_ORDER => 5,
        _ => 1,
    }
}

/// Spaces requests by weight: one unit of weight takes `unit`, with [`BURST`] units in hand.
pub struct Pacer {
    unit: Duration,
    /// When everything spent so far is paid for.
    paid: Mutex<Instant>,
}

impl Pacer {
    pub fn new(unit: Duration) -> Self {
        Self {
            unit,
            paid: Mutex::new(Instant::now()),
        }
    }

    /// Books `weight` at `now` and says how long to wait before sending.
    fn book(&self, weight: u32, now: Instant) -> Duration {
        let mut paid = self.paid.lock().unwrap_or_else(PoisonError::into_inner);
        *paid = (*paid).max(now) + self.unit * weight;
        paid.saturating_duration_since(now)
            .saturating_sub(self.unit * BURST)
    }

    fn wait(&self, weight: u32) {
        let wait = self.book(weight, Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

pub struct Api {
    http: HttpClient,
    clock: Arc<dyn Clock>,
    pacer: Pacer,
    /// Pionex's time minus this computer's, in milliseconds.
    offset_ms: AtomicI64,
    banned_until: Mutex<Option<Instant>>,
}

impl Api {
    pub fn new(http: HttpClient, clock: Arc<dyn Clock>, unit: Duration) -> Self {
        Self {
            http: http.with_fixed_block(BAN_MS),
            clock,
            pacer: Pacer::new(unit),
            offset_ms: AtomicI64::new(0),
            banned_until: Mutex::new(None),
        }
    }

    pub fn scrubber(&self) -> Scrubber {
        self.http.scrubber().clone()
    }

    /// Pionex's time now, as far as it is known.
    pub fn server_now_ms(&self) -> i64 {
        self.server_time_of(self.clock.now_ms())
    }

    /// A time kept on this computer's clock, as Pionex's clock reads it.
    pub fn server_time_of(&self, local_ms: i64) -> i64 {
        local_ms.saturating_add(self.offset_ms.load(Ordering::SeqCst))
    }

    /// Learns the clock's difference from an answer. Some refusals state seconds (read live).
    fn note_time(&self, answer: &Value) -> bool {
        let Some(stamp) = answer.get("timestamp").and_then(Value::as_i64) else {
            return false;
        };
        let ms = if stamp < 100_000_000_000 {
            stamp.saturating_mul(1000)
        } else {
            stamp
        };
        if ms <= 0 {
            return false;
        }
        self.offset_ms
            .store(ms - self.clock.now_ms(), Ordering::SeqCst);
        true
    }

    /// How much of a ban is left.
    fn ban_left(&self) -> Option<u64> {
        let until = (*self
            .banned_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner))?;
        let left = until.saturating_duration_since(Instant::now());
        (!left.is_zero()).then(|| u64::try_from(left.as_millis()).unwrap_or(BAN_MS).max(1))
    }

    /// The parameters in the order they are signed and sent: sorted by name, with the time unless
    /// the path is public.
    fn parameters(&self, path: &str, query: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        if !is_public(path) {
            pairs.push(("timestamp".to_owned(), self.server_now_ms().to_string()));
        }
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    /// A read, public or private: the `data` of the answer. Repeated on a transient failure, and
    /// once more with a corrected clock when Pionex refuses the time.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        match self.read_once(path, query) {
            Err(error) if error.code.as_deref() == Some(INVALID_TIMESTAMP) => {
                self.read_once(path, query)
            }
            other => other,
        }
    }

    fn read_once(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        // Every attempt spends its weight, and has the time it is sent at.
        let answer = self
            .http
            .repeated(|| {
                if let Some(left) = self.ban_left() {
                    return Err(rate_limited(Some(left)));
                }
                self.pacer.wait(weight_of(path));
                let pairs = self.parameters(path, query);
                let pairs: Vec<(&str, &str)> = pairs
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .collect();
                self.http.get_once(path, &pairs)
            })
            .map_err(|error| self.refine(error, false))?;
        self.open(&answer, false)
    }

    /// A request that changes state, with a JSON body. Sent once; never repeated.
    pub fn write(&self, method: &str, path: &str, body: &Value) -> Result<Value> {
        if self.ban_left().is_some() {
            return Err(BrokerError::invalid(
                "Pionex is rate limiting this computer or this account, so nothing was sent. Wait a minute before trying again.",
            ));
        }
        self.pacer.wait(weight_of(path));
        let pairs = self.parameters(path, &[]);
        let pairs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let answer = self
            .http
            .write_json(method, path, &pairs, body)
            .map_err(|error| self.refine(error, true))?;
        self.open(&answer, true)
    }

    /// An HTTP error put in Pionex's terms.
    fn refine(&self, error: BrokerError, write: bool) -> BrokerError {
        if let ErrorKind::RateLimited { retry_after_ms } = error.kind {
            let wait = retry_after_ms.unwrap_or(BAN_MS);
            *self
                .banned_until
                .lock()
                .unwrap_or_else(PoisonError::into_inner) =
                Some(Instant::now() + Duration::from_millis(wait));
            return self.clean(BrokerError {
                detail: error.detail,
                ..rate_limited(Some(wait))
            });
        }
        // The reference also lists 400 and 401 answers with a code of its own. A code decides only
        // where the status said the request was refused: never what an unfinished write did.
        if matches!(
            error.kind,
            ErrorKind::Auth | ErrorKind::Permission | ErrorKind::Rejected | ErrorKind::NotFound
        ) && let Some(code) = error.code.as_deref()
            && is_known(code)
        {
            let message = error.user_text.clone();
            return self.clean(classify(code, &message, write));
        }
        let refined = match error.kind {
            // A bare 404 is a wrong path (read live: "404 Route Not Found"), never "no such
            // order".
            ErrorKind::NotFound => BrokerError {
                kind: if write {
                    ErrorKind::OutcomeUnknown
                } else {
                    ErrorKind::Invalid
                },
                user_text: "Pionex could not find that.".to_owned(),
                ..error
            },
            // A status alone, or with a code that is not known, does not say what a write did.
            ErrorKind::Rejected if write => BrokerError {
                kind: ErrorKind::OutcomeUnknown,
                user_text:
                    "Pionex could not say what became of the request. It may have been carried out."
                        .to_owned(),
                ..error
            },
            _ => error,
        };
        self.clean(refined)
    }

    /// The `data` of an answer (null when it has none), or the error it carries.
    fn open(&self, answer: &Value, write: bool) -> Result<Value> {
        self.note_time(answer);
        match answer.get("result").and_then(Value::as_bool) {
            Some(true) => Ok(answer.get("data").cloned().unwrap_or(Value::Null)),
            Some(false) => {
                // Scrubbed before `classify` cuts it: a credential across the cut would no longer be
                // recognised.
                let field = |name: &str| {
                    let text = answer.get(name).and_then(Value::as_str).unwrap_or_default();
                    self.http.scrubber().scrub(text)
                };
                Err(self.clean(classify(&field("code"), &field("message"), write)))
            }
            None if write => Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Pionex sent a reply to the request that could not be read. It may have been carried out.",
            )),
            None => Err(BrokerError::new(
                ErrorKind::Invalid,
                "Pionex sent a reply that could not be read.",
            )),
        }
    }

    /// An error with everything that identifies a credential taken out.
    fn clean(&self, mut error: BrokerError) -> BrokerError {
        let scrub = |text: &str| self.http.scrubber().scrub(text);
        error.user_text = scrub(&error.user_text);
        error.detail = scrub(&error.detail);
        error.code = error.code.as_deref().map(scrub);
        error
    }
}

fn rate_limited(wait: Option<u64>) -> BrokerError {
    BrokerError::new(
        ErrorKind::RateLimited {
            retry_after_ms: wait,
        },
        "Pionex is rate limiting this computer or this account. Wait a minute before trying again.",
    )
}

/// The text Pionex sent, for a sentence: one line, shortened, with no final full stop.
fn echo(text: &str) -> String {
    let flat: String = text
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

/// Codes of a key or a signature that is not accepted, with what to do about it.
const CREDENTIALS: &[(&str, &str)] = &[
    (
        "APIKEY_LOST",
        "Pionex did not get an API key. Enter the key again.",
    ),
    (
        "SIGNATURE_LOST",
        "Pionex did not get a signature. Enter the API secret again.",
    ),
    (
        "INVALID_APIKEY",
        "Pionex does not know this API key. Check that it was copied whole and still exists.",
    ),
    // The older reference spells it this way.
    (
        "INVALIE_APIKEY",
        "Pionex does not know this API key. Check that it was copied whole and still exists.",
    ),
    (
        "INVALID_SIGNATURE",
        "Pionex did not accept the signature. Check that the API secret belongs to this API key and was copied whole.",
    ),
    (
        "APIKEY_EXPIRED",
        "This API key has expired. Create a new one in Pionex's API Management.",
    ),
    (
        "IP_NOT_WHITELISTED",
        "Pionex refuses this computer's IP address for this key. Add it to the key's IP list.",
    ),
];

/// Codes that say an order was refused before it existed, with the reason in words. An empty
/// reason is Pionex's own text.
const REFUSALS: &[(&str, &str)] = &[
    ("TRADE_INVALID_SYMBOL", "Pionex does not trade this market."),
    // As the reference spells it in one example.
    ("TRADE_INVAILD_SYMBOL", "Pionex does not trade this market."),
    ("TRADE_PARAMETER_ERROR", ""),
    (
        "TRADE_NOT_ENOUGH_MONEY",
        "The balance is not enough for this order.",
    ),
    (
        "TRADE_PRICE_FILTER_DENIED",
        "The price is too far from the market's price.",
    ),
    (
        "TRADE_SIZE_FILTER_DENIED",
        "The size is outside what this market allows.",
    ),
    (
        "TRADE_AMOUNT_FILTER_DENIED",
        "The order's value is outside what this market allows.",
    ),
    (
        "TRADE_OPEN_ORDER_EXCEED_LIMIT",
        "There are too many open orders in this market already.",
    ),
    ("TRADE_OPERATION_DENIED", ""),
];

/// Codes of a read that asked for a market or a value Pionex does not have.
const BAD_READS: &[&str] = &[
    "MARKET_INVALID_SYMBOL",
    "MARKET_PARAMETER_ERROR",
    "MARKET_INVALID_TIME",
    "TAPI_QUOTE_INVALID_SYMBOL",
];

const NOT_FOUND: &str = "TRADE_ORDER_NOT_FOUND";
const PERMISSION: &str = "PERMISSION_DENIED";
const REPEATED_ID: &str = "TRADE_REPEAT_CLIENT_ORDER_ID";

fn is_known(code: &str) -> bool {
    CREDENTIALS.iter().any(|(known, _)| *known == code)
        || REFUSALS.iter().any(|(known, _)| *known == code)
        || BAD_READS.contains(&code)
        || [NOT_FOUND, PERMISSION, REPEATED_ID, INVALID_TIMESTAMP].contains(&code)
}

/// Whether an error says that Pionex has no such market.
pub fn is_unknown_market(error: &BrokerError) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "TRADE_INVALID_SYMBOL"
                | "TRADE_INVAILD_SYMBOL"
                | "MARKET_INVALID_SYMBOL"
                | "TAPI_QUOTE_INVALID_SYMBOL"
        )
    )
}

/// [`is_unknown_market`] of a request to the market list, which refuses a name it does not have with
/// a code that anywhere else may mean any other parameter.
pub fn is_unlisted(error: &BrokerError) -> bool {
    is_unknown_market(error) || error.code.as_deref() == Some("MARKET_PARAMETER_ERROR")
}

/// What one of Pionex's codes means. `write` says whether the request changes state.
pub fn classify(code: &str, message: &str, write: bool) -> BrokerError {
    let said = echo(message);
    let error = if let Some((_, text)) = CREDENTIALS.iter().find(|(known, _)| *known == code) {
        BrokerError::new(ErrorKind::Auth, *text)
    } else if let Some((_, text)) = REFUSALS.iter().find(|(known, _)| *known == code) {
        BrokerError::new(
            if write {
                ErrorKind::Rejected
            } else {
                ErrorKind::Invalid
            },
            if text.is_empty() {
                format!("Pionex refused the request: {said}.")
            } else {
                (*text).to_owned()
            },
        )
    } else if code == PERMISSION {
        BrokerError::new(
            ErrorKind::Permission,
            "This API key lacks a permission for that. Turn on Enable reading and Enable trading for it in Pionex's API Management.",
        )
    } else if code == INVALID_TIMESTAMP {
        let text =
            "Pionex says this computer's clock is off. Set the clock to update automatically.";
        if write {
            BrokerError::new(ErrorKind::Rejected, format!("{text} Nothing was done."))
        } else {
            BrokerError::new(ErrorKind::Transient, text)
        }
    } else if code == NOT_FOUND {
        BrokerError::new(ErrorKind::NotFound, "Pionex has no such order.")
    } else if write && code == REPEATED_ID {
        BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Pionex already has an order under this id. It must be looked up.",
        )
    } else if write {
        BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Pionex could not say what became of the request. It may have been carried out.",
        )
    } else {
        BrokerError::new(
            ErrorKind::Invalid,
            format!("Pionex refused the request: {said}."),
        )
    };
    let code: String = code.chars().take(60).collect();
    let detail = format!("Pionex said: {code}: {said}");
    error.with_code(code).with_detail(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(code: &str, write: bool) -> ErrorKind {
        classify(code, "some reason.", write).kind
    }

    #[test]
    fn credentials_and_permissions_are_told_apart_on_reads_and_writes() {
        for write in [false, true] {
            for (code, _) in CREDENTIALS {
                assert_eq!(kind(code, write), ErrorKind::Auth, "{code}");
            }
            assert_eq!(kind("PERMISSION_DENIED", write), ErrorKind::Permission);
            assert_eq!(kind("TRADE_ORDER_NOT_FOUND", write), ErrorKind::NotFound);
        }
        assert_eq!(kind("INVALID_TIMESTAMP", false), ErrorKind::Transient);
        assert_eq!(kind("INVALID_TIMESTAMP", true), ErrorKind::Rejected);
    }

    /// Only a code that says the request was refused before it was carried out may be a `Rejected`.
    /// A repeated id and a code never seen may both mean the order is live.
    #[test]
    fn a_write_is_a_refusal_only_when_pionex_named_one() {
        for (code, _) in REFUSALS {
            assert_eq!(kind(code, true), ErrorKind::Rejected, "{code}");
            assert_eq!(kind(code, false), ErrorKind::Invalid, "{code}");
        }
        for code in ["TRADE_REPEAT_CLIENT_ORDER_ID", "INTERNAL_ERROR", ""] {
            assert_eq!(kind(code, true), ErrorKind::OutcomeUnknown, "{code:?}");
            assert_eq!(kind(code, false), ErrorKind::Invalid, "{code:?}");
        }
    }

    #[test]
    fn weight_is_spent_at_half_of_what_pionex_allows() {
        let unit = Duration::from_millis(200);
        let start = Instant::now();
        let pacer = Pacer {
            unit,
            paid: Mutex::new(start),
        };
        // The burst goes at once, and every further unit of weight takes its 200 ms.
        assert_eq!(pacer.book(5, start), Duration::ZERO);
        assert_eq!(pacer.book(1, start), unit);
        assert_eq!(pacer.book(5, start), unit * 6);
        // A quiet spell gives the burst back and no more than that.
        let later = start + Duration::from_secs(60);
        assert_eq!(pacer.book(5, later), Duration::ZERO);
        assert_eq!(pacer.book(5, later), unit * 5);
    }

    #[test]
    fn heavy_endpoints_weigh_five() {
        for path in [SYMBOLS, OPEN_ORDERS, ALL_ORDERS, FILLS, FILLS_BY_ORDER] {
            assert_eq!(weight_of(path), 5, "{path}");
        }
        for path in [ORDER, ORDER_BY_CLIENT_ID, BALANCES, BOOK_TICKERS] {
            assert_eq!(weight_of(path), 1, "{path}");
        }
    }
}
