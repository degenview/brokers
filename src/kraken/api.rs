//! Kraken's REST envelope and its errors.
//!
//! Every answer is `{"error": [...], "result": ...}`, and a refusal is usually still **HTTP 200**
//! with the reason in `error`. So a 2xx is not a success until `error` has been read, and the
//! mapping from Kraken's strings to this crate's [`ErrorKind`]s lives here and nowhere else.
//!
//! Two rules decide what an error means for a request that changes state:
//!
//! * Only Kraken's *named refusals* (`EOrder:Insufficient funds`, `EGeneral:Invalid arguments`, a
//!   market in `cancel_only` mode, a bad key, a bad nonce) are reported as refusals: each is
//!   decided before an order exists.
//! * Anything else on a write, including a string this adapter has never seen, is
//!   [`ErrorKind::OutcomeUnknown`]. The order may have been placed.
//!
//! Private requests are also serialised here: Kraken refuses a nonce that is not larger than the
//! last one it saw, so two threads must not take nonces in one order and reach Kraken in the other.

use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;

use super::signer::KrakenSigner;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest Kraken string that is repeated in an error.
const ECHO_LIMIT: usize = 120;
/// How long a rate-limited answer without a time asks to wait.
const DEFAULT_RETRY_MS: u64 = 5_000;
/// Kraken's lockout after repeated bad keys or nonces is about this long (it documents "~20
/// minutes"; the figure is what the documentation says, not something measured).
const LOCKOUT_MS: u64 = 20 * 60 * 1000;
const MAX_THROTTLE_MS: u64 = 60_000;

/// What a request is for, which decides what Kraken's faults and refusals mean.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Intent {
    /// Changes nothing and is worth repeating.
    Read,
    /// A dry run of an order or an edit (`validate=true`): changes nothing, and a refusal of the
    /// order is a finding, not a failure.
    Validate,
    /// Changes state. Sent once.
    Write,
}

pub struct Api {
    http: HttpClient,
    signer: Arc<KrakenSigner>,
    /// Held for the whole of every private request, signing and sending included.
    gate: Mutex<()>,
}

impl Api {
    pub fn new(http: HttpClient, signer: Arc<KrakenSigner>) -> Self {
        Self {
            http,
            signer,
            gate: Mutex::new(()),
        }
    }

    /// A moment of this computer's clock on Kraken's, as far as it is known.
    pub fn as_server_ms(&self, local_ms: i64) -> i64 {
        self.signer.as_server_ms(local_ms)
    }

    /// A public read (`/0/public/<name>`). Repeated on a transient failure.
    pub fn public(&self, name: &str, query: &[(&str, &str)]) -> Result<Value> {
        let path = format!("/0/public/{name}");
        let answer = self.http.get(&path, query).map_err(|e| self.clean(e))?;
        self.open(answer, Intent::Read)
    }

    /// A private read: it changes nothing, so a transient failure is repeated (each time with a new
    /// nonce).
    pub fn read(&self, name: &str, fields: &[(&str, &str)]) -> Result<Value> {
        self.private(name, fields, Intent::Read)
    }

    /// A private dry run (`validate=true` is among `fields`). Repeated like a read.
    pub fn validate(&self, name: &str, fields: &[(&str, &str)]) -> Result<Value> {
        self.private(name, fields, Intent::Validate)
    }

    fn private(&self, name: &str, fields: &[(&str, &str)], intent: Intent) -> Result<Value> {
        let path = format!("/0/private/{name}");
        let answer = {
            let _turn = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
            self.http
                .post_form_read(&path, fields)
                .map_err(|e| self.clean(e))?
        };
        self.open(answer, intent)
    }

    /// A private request that changes state. Sent once; never repeated.
    pub fn write(&self, name: &str, fields: &[(&str, &str)]) -> Result<Value> {
        let path = format!("/0/private/{name}");
        let answer = {
            let _turn = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
            self.http
                .post_form(&path, fields)
                .map_err(|e| self.clean(e))?
        };
        self.open(answer, Intent::Write)
    }

    /// The `result` of an answer, or the error it carries.
    fn open(&self, answer: Value, intent: Intent) -> Result<Value> {
        let errors: Vec<String> = answer
            .get("error")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    // `W…` entries are warnings: the request was carried out.
                    .filter(|text| !text.starts_with('W'))
                    .map(|text| self.safe(text))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(first) = errors.first() {
            let mut error = classify(first, intent, self.signer.server_now_ms());
            if errors.len() > 1 {
                error.detail = format!("{} (all: {})", error.detail, errors.join(", "));
            }
            return Err(self.clean(error));
        }
        match answer.get("result") {
            Some(result) if !result.is_null() => Ok(result.clone()),
            _ if intent == Intent::Write => Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Kraken's reply to the request had no result. It may have been carried out.",
            )),
            _ => Err(BrokerError::new(
                ErrorKind::Invalid,
                "Kraken sent a reply that could not be read.",
            )),
        }
    }

    /// Kraken's own text, made safe to repeat: no control characters, cut short, nothing that was
    /// sent in the request.
    fn safe(&self, text: &str) -> String {
        let cleaned: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(ECHO_LIMIT)
            .collect();
        self.signer
            .redact(&self.http.scrubber().scrub(cleaned.trim()))
    }

    /// An error with everything that identifies a request or a credential taken out.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| self.signer.redact(&self.http.scrubber().scrub(text));
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }
}

/// What one of Kraken's error strings means. `code` has been made safe already.
pub fn classify(code: &str, intent: Intent, server_now_ms: i64) -> BrokerError {
    let lower = code.to_ascii_lowercase();
    let rest = code.split_once(':').map_or("", |(_, rest)| rest);
    let detail = format!("Kraken said: {code}");
    let error = classify_kind(&lower, rest, intent, server_now_ms);
    error.with_code(code).with_detail(detail)
}

fn rate_limited(retry_after_ms: u64) -> BrokerError {
    BrokerError::new(
        ErrorKind::RateLimited {
            retry_after_ms: Some(retry_after_ms),
        },
        "Kraken is rate limiting this key. Wait a moment.",
    )
}

fn classify_kind(lower: &str, rest: &str, intent: Intent, server_now_ms: i64) -> BrokerError {
    let write = intent == Intent::Write;
    // An order or an edit being checked or sent: its refusals are about the order.
    let ordering = intent != Intent::Read;
    // Credentials.
    if lower.starts_with("eapi:invalid key") || lower.starts_with("eapi:invalid signature") {
        return BrokerError::new(
            ErrorKind::Auth,
            "Kraken did not accept the API key or its private key. Check that both were copied whole, that the key still exists, and that its IP address restriction allows this computer.",
        );
    }
    if lower.starts_with("eapi:invalid nonce") {
        // Decided before anything is read: a write was not carried out.
        let text = "Kraken refused the request's nonce, which must grow with every request. Another program using the same API key may be sending larger ones: give DegenView a key of its own.";
        return if write {
            BrokerError::new(ErrorKind::Rejected, format!("{text} Nothing was placed."))
        } else {
            BrokerError::new(ErrorKind::Transient, text)
        };
    }
    if lower.starts_with("egeneral:temporary lockout") {
        return BrokerError::new(
            ErrorKind::RateLimited {
                retry_after_ms: Some(LOCKOUT_MS),
            },
            "Kraken has locked this key out for a while after too many refused requests. Wait about twenty minutes.",
        );
    }
    if lower.contains("rate limit") || lower.starts_with("eauth:too many") {
        return rate_limited(DEFAULT_RETRY_MS);
    }
    if lower.starts_with("eservice:throttled") {
        // `EService:Throttled:<unix seconds when to try again>`.
        let wait = rest
            .rsplit(':')
            .next()
            .and_then(|text| text.trim().parse::<i64>().ok())
            .map_or(DEFAULT_RETRY_MS, |at| {
                u64::try_from(at.saturating_mul(1000).saturating_sub(server_now_ms))
                    .unwrap_or(0)
                    .clamp(1000, MAX_THROTTLE_MS)
            });
        return rate_limited(wait);
    }
    if lower.starts_with("eauth:") {
        return BrokerError::new(
            ErrorKind::Auth,
            "Kraken did not accept this key. Check the key and its permissions.",
        );
    }
    if lower.starts_with("egeneral:permission denied")
        || lower.starts_with("eaccount:invalid permissions")
        || lower.starts_with("eapi:invalid permissions")
    {
        return BrokerError::new(
            ErrorKind::Permission,
            "This API key lacks a permission for that. In Kraken's API settings tick the permissions the setup steps list.",
        );
    }
    // Market states: refused before an order exists.
    if lower.starts_with("eservice:market in") {
        return BrokerError::new(
            ErrorKind::Rejected,
            format!("Kraken is not taking this order in the market's current state ({rest})."),
        );
    }
    if lower.starts_with("eorder:unknown order") || lower.starts_with("equery:unknown order") {
        return BrokerError::new(ErrorKind::NotFound, "Kraken has no such open order.");
    }
    if lower.starts_with("equery:unknown asset") || lower.starts_with("equery:invalid asset") {
        return if ordering {
            BrokerError::new(ErrorKind::Rejected, "Kraken does not know that market.")
        } else {
            BrokerError::new(ErrorKind::NotFound, "Kraken does not know that market.")
        };
    }
    // Named refusals of an order or a request.
    if lower.starts_with("eorder:")
        || lower.starts_with("egeneral:invalid arguments")
        || lower.starts_with("etrade:")
        || lower.starts_with("equery:")
    {
        return if ordering {
            BrokerError::new(
                ErrorKind::Rejected,
                format!("Kraken refused the order: {}.", sentence(rest)),
            )
        } else {
            BrokerError::new(
                ErrorKind::Invalid,
                format!("Kraken refused the request: {}.", sentence(rest)),
            )
        };
    }
    // Everything else is a fault or something not known here.
    if write {
        return BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Kraken could not say what became of the request. It may have been carried out.",
        );
    }
    if lower.starts_with("eservice:") || lower.starts_with("egeneral:internal") {
        return BrokerError::new(
            ErrorKind::Transient,
            "Kraken is busy or unavailable. Try again.",
        );
    }
    BrokerError::new(ErrorKind::Invalid, "Kraken refused the request.")
}

/// `Order minimum not met` as it is shown.
fn sentence(rest: &str) -> String {
    let rest = rest.trim().trim_end_matches('.');
    if rest.is_empty() {
        "no reason was given".to_owned()
    } else {
        rest.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(code: &str, write: bool) -> ErrorKind {
        let intent = if write { Intent::Write } else { Intent::Read };
        classify(code, intent, 1_000_000).kind
    }

    /// Every error string on Kraken's "Spot REST errors" page (checked 2026-12-14), as a sent
    /// order meets it and as a read meets it. What matters most: only the strings that say the
    /// request was refused *before* it was carried out may be a `Rejected`; a timeout
    /// (`EService:Deadline elapsed`), an outage or an internal error on a write is `OutcomeUnknown`,
    /// because the page itself says the order may have been placed.
    #[test]
    fn every_documented_error_is_read_the_safe_way() {
        use ErrorKind::{Auth, Invalid, OutcomeUnknown, Permission, Rejected, Transient};
        let limited = |code: &str, write: bool| {
            assert!(
                matches!(kind(code, write), ErrorKind::RateLimited { .. }),
                "{code} (write: {write})"
            );
        };
        // (code, as a write, as a read)
        let table = [
            ("EAPI:Invalid key", Auth, Auth),
            ("EAPI:Invalid signature", Auth, Auth),
            ("EAPI:Invalid nonce", Rejected, Transient),
            ("EGeneral:Permission denied", Permission, Permission),
            ("EAccount:Invalid permissions", Permission, Permission),
            ("EAuth:Account temporary disabled", Auth, Auth),
            ("EAuth:Account unconfirmed", Auth, Auth),
            ("EOrder:Insufficient funds", Rejected, Invalid),
            ("EOrder:Order minimum not met", Rejected, Invalid),
            ("EOrder:Cost minimum not met", Rejected, Invalid),
            ("EOrder:Tick size check failed", Rejected, Invalid),
            ("EOrder:Invalid price", Rejected, Invalid),
            ("EOrder:Orders limit exceeded", Rejected, Invalid),
            ("EOrder:Scheduled orders limit exceeded", Rejected, Invalid),
            ("EOrder:Positions limit exceeded", Rejected, Invalid),
            ("EOrder:Reduce only:Non-PC", Rejected, Invalid),
            ("EOrder:Margin allowance exceeded", Rejected, Invalid),
            ("EOrder:Insufficient margin", Rejected, Invalid),
            ("EService:Market in cancel_only mode", Rejected, Rejected),
            ("EService:Market in post_only mode", Rejected, Rejected),
            ("EGeneral:Invalid arguments", Rejected, Invalid),
            (
                "EGeneral:Invalid arguments:Index unavailable",
                Rejected,
                Invalid,
            ),
            ("ETrade:Invalid request", Rejected, Invalid),
            // Not known to have been refused: the order may exist.
            ("EService:Unavailable", OutcomeUnknown, Transient),
            ("EService:Deadline elapsed", OutcomeUnknown, Transient),
            ("EService:Busy", OutcomeUnknown, Transient),
            ("EGeneral:Internal error", OutcomeUnknown, Transient),
            ("EGeneral:Internal error:5", OutcomeUnknown, Transient),
            ("EFunding:Max fee exceeded", OutcomeUnknown, Invalid),
            ("EBM:limit exceeded:CAL", OutcomeUnknown, Invalid),
            ("ESomething:Never seen before", OutcomeUnknown, Invalid),
        ];
        for (code, write, read) in table {
            assert_eq!(kind(code, true), write, "{code} as a write");
            assert_eq!(kind(code, false), read, "{code} as a read");
        }
        for code in [
            "EAPI:Rate limit exceeded",
            "EOrder:Rate limit exceeded",
            "EOrder:Domain rate limit exceeded",
            "EAuth:Rate limit exceeded",
            "EAuth:Too many requests",
            "EGeneral:Temporary lockout",
            "EService:Throttled:1000030",
        ] {
            limited(code, true);
            limited(code, false);
        }
    }

    #[test]
    fn credentials_permissions_and_limits_are_told_apart() {
        for code in [
            "EAPI:Invalid key",
            "EAPI:Invalid signature",
            "EAuth:Account temporarily disabled",
        ] {
            assert_eq!(kind(code, false), ErrorKind::Auth, "{code}");
            assert_eq!(kind(code, true), ErrorKind::Auth, "{code}");
        }
        assert_eq!(
            kind("EGeneral:Permission denied", true),
            ErrorKind::Permission
        );
        assert_eq!(
            kind("EAccount:Invalid permissions", false),
            ErrorKind::Permission
        );
        for code in [
            "EAPI:Rate limit exceeded",
            "EOrder:Rate limit exceeded",
            "EService:Throttled:1000100",
        ] {
            assert!(
                matches!(kind(code, true), ErrorKind::RateLimited { .. }),
                "{code}"
            );
        }
        let lockout = classify("EGeneral:Temporary lockout", Intent::Read, 0);
        assert_eq!(
            lockout.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(LOCKOUT_MS)
            }
        );
    }

    #[test]
    fn a_throttle_waits_until_the_time_it_names() {
        let at = classify(
            "EService:Throttled:1700000003",
            Intent::Read,
            1_700_000_000_000,
        );
        assert_eq!(
            at.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(3000)
            }
        );
        let far = classify(
            "EService:Throttled:9999999999",
            Intent::Read,
            1_700_000_000_000,
        );
        assert_eq!(
            far.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(MAX_THROTTLE_MS)
            }
        );
        let junk = classify("EService:Throttled:soon", Intent::Read, 0);
        assert_eq!(
            junk.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(DEFAULT_RETRY_MS)
            }
        );
    }

    #[test]
    fn named_refusals_are_refusals_and_everything_else_on_a_write_is_unknown() {
        for code in [
            "EOrder:Insufficient funds",
            "EOrder:Order minimum not met",
            "EOrder:Cost minimum not met",
            "EOrder:Invalid price",
            "EGeneral:Invalid arguments:volume",
            "EService:Market in cancel_only mode",
            "EAPI:Invalid nonce",
            "ETrade:Invalid request",
        ] {
            assert_eq!(kind(code, true), ErrorKind::Rejected, "{code}");
        }
        for code in [
            "EService:Unavailable",
            "EService:Busy",
            "EService:Deadline elapsed",
            "EGeneral:Internal error",
            "EGeneral:Internal error:12",
            "ESomething:Never seen before",
            "",
        ] {
            assert_eq!(kind(code, true), ErrorKind::OutcomeUnknown, "{code:?}");
        }
    }

    #[test]
    fn a_read_that_hits_a_fault_is_worth_repeating_and_an_unknown_string_is_not_a_success() {
        assert_eq!(kind("EService:Unavailable", false), ErrorKind::Transient);
        assert_eq!(kind("EGeneral:Internal error", false), ErrorKind::Transient);
        assert_eq!(kind("EAPI:Invalid nonce", false), ErrorKind::Transient);
        assert_eq!(kind("EWhat:Is this", false), ErrorKind::Invalid);
        assert_eq!(kind("EOrder:Unknown order", false), ErrorKind::NotFound);
        assert_eq!(
            kind("EQuery:Unknown asset pair", false),
            ErrorKind::NotFound
        );
        assert_eq!(kind("EQuery:Unknown asset pair", true), ErrorKind::Rejected);
    }

    #[test]
    fn a_dry_run_reports_a_refusal_as_one_and_a_fault_as_a_fault() {
        let refused = classify("EOrder:Insufficient funds", Intent::Validate, 0);
        assert_eq!(refused.kind, ErrorKind::Rejected);
        let fault = classify("EService:Unavailable", Intent::Validate, 0);
        assert_eq!(fault.kind, ErrorKind::Transient);
    }

    #[test]
    fn a_refusal_carries_krakens_reason_as_a_sentence() {
        let error = classify("EOrder:Order minimum not met", Intent::Write, 0);
        assert_eq!(
            error.to_string(),
            "Kraken refused the order: Order minimum not met."
        );
        assert_eq!(error.code.as_deref(), Some("EOrder:Order minimum not met"));
    }
}
