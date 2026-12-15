//! OKX's REST envelope and its errors.
//!
//! Every answer is `{"code": "0", "msg": "", "data": [...]}`. A refusal is either an HTTP error
//! with the same envelope (an authentication failure is a 401 whose body has no `data`) or, for
//! the order endpoints, an HTTP 200 whose top-level `code` is `"1"` and whose `data[0].sCode` and
//! `sMsg` say why. So a 2xx is not a success until the codes have been read, and the mapping from
//! OKX's codes to this crate's [`ErrorKind`]s lives here and nowhere else.
//!
//! Two rules decide what an error means for a request that changes state:
//!
//! * Only OKX's *named refusals* (the 51xxx order codes other than the timeouts, bad parameters,
//!   credentials, permissions, rate limits) are reported as refusals: each is decided before an
//!   order exists.
//! * Anything else on a write, including a code this adapter has never seen, a timeout (`50004`,
//!   `51054`, `51149`) and a duplicate client id, is [`ErrorKind::OutcomeUnknown`]. The order may
//!   have been placed.

use serde_json::Value;

use super::wire::AckDto;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest OKX string that is repeated in an error.
const ECHO_LIMIT: usize = 140;
/// How long a rate-limited answer without a time asks to wait. OKX counts in windows of 2 seconds
/// and sends no `Retry-After`.
const RETRY_MS: u64 = 2_000;

pub struct Api {
    http: HttpClient,
}

impl Api {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// A read, public or private (the signer leaves public paths unsigned). Repeated on a
    /// transient failure. The rows of `data`.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let answer = self
            .http
            .get(path, query)
            .map_err(|e| self.refine(e, false))?;
        self.open(&answer, false)
    }

    /// A request that changes state. Sent once; never repeated. The accepted row.
    pub fn write(&self, path: &str, body: &Value) -> Result<AckDto> {
        let answer = self
            .http
            .post(path, body)
            .map_err(|e| self.refine(e, true))?;
        let rows = self.open(&answer, true)?;
        let row = rows.into_iter().next().ok_or_else(|| {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "OKX's reply to the request had no result. It may have been carried out.",
            )
        })?;
        serde_json::from_value(row).map_err(|_| {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "OKX's reply to the request could not be read. It may have been carried out.",
            )
        })
    }

    /// An HTTP error with OKX's own code put right: the status says little (a 400 can be a timeout
    /// OKX says nothing about, a 200 can be a refusal).
    fn refine(&self, error: BrokerError, write: bool) -> BrokerError {
        let Some(code) = error.code.clone() else {
            return error;
        };
        // The text OKX sent is in `detail` after the last colon, already scrubbed.
        let msg = error
            .detail
            .rsplit_once(": ")
            .map_or("", |(_, note)| note)
            .to_owned();
        let named = classify(&code, &msg, write);
        // A read that hits a code this adapter does not know stays the fault the status said.
        if !write && named.kind == ErrorKind::Invalid && !code.starts_with("51") {
            return error;
        }
        let detail = error.detail.clone();
        self.clean(named.with_detail(detail))
    }

    /// The rows of an answer, or the error it carries.
    fn open(&self, answer: &Value, write: bool) -> Result<Vec<Value>> {
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let code = text(answer, "code");
        let rows = answer
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if code == "0" {
            // A place, cancel or amend that "succeeded" can still carry a refusal in its row.
            if write
                && let Some(row) = rows.first()
                && let s_code = text(row, "sCode")
                && !s_code.is_empty()
                && s_code != "0"
            {
                return Err(self.clean(classify(&s_code, &text(row, "sMsg"), true)));
            }
            return Ok(rows);
        }
        // `"1"` (and `"2"` for a batch that partly worked) carry the reason in the first row.
        if let Some(row) = rows.first() {
            let s_code = text(row, "sCode");
            if !s_code.is_empty() && s_code != "0" {
                return Err(self.clean(classify(&s_code, &text(row, "sMsg"), write)));
            }
        }
        if code.is_empty() {
            return Err(if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "OKX sent a reply to the request that could not be read. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Invalid,
                    "OKX sent a reply that could not be read.",
                )
            });
        }
        Err(self.clean(classify(&code, &text(answer, "msg"), write)))
    }

    /// An error with everything that identifies a credential taken out, and OKX's text made safe.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| safe(&self.http, text);
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }
}

/// OKX's own text, made safe to repeat: no control characters, cut short, no credential.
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

/// The text OKX sent, for a sentence: shortened, with no final full stop.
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
        "OKX is rate limiting this key. Wait a moment.",
    )
}

/// What one of OKX's codes means. `write` says whether the request changes state.
pub fn classify(code: &str, msg: &str, write: bool) -> BrokerError {
    let error = classify_kind(code, msg, write);
    let detail = if msg.trim().is_empty() {
        format!("OKX said: {code}")
    } else {
        format!("OKX said: {code}: {}", echo(msg))
    };
    error.with_code(code).with_detail(detail)
}

fn classify_kind(code: &str, msg: &str, write: bool) -> BrokerError {
    let number = code.parse::<u32>().unwrap_or(0);
    match code {
        // Credentials.
        "50111" | "50119" | "60005" | "60032" | "50103" => BrokerError::new(
            ErrorKind::Auth,
            "OKX does not know this API key. Check that it was copied whole, that it was made for a live account (not a demo account), that the account region chosen is the one the account was registered in (OKX runs a separate service for each, and a key works only on its own) and that it still exists.",
        ),
        "50113" | "60007" | "50106" => BrokerError::new(
            ErrorKind::Auth,
            "OKX did not accept the secret key. Check that it was copied whole.",
        ),
        "50105" | "60024" | "50104" => BrokerError::new(
            ErrorKind::Auth,
            "OKX did not accept the passphrase. It is the one chosen when the key was created.",
        ),
        "50110" | "50121" => BrokerError::new(
            ErrorKind::Auth,
            "OKX refuses this computer's IP address for this key. Add it to the key's IP list, or make the list match the address this computer uses now.",
        ),
        "50101" => BrokerError::new(
            ErrorKind::Auth,
            "This is a demo trading key. Create a key for live trading.",
        ),
        "50100" | "50114" | "60009" | "63999" | "50107" => BrokerError::new(
            ErrorKind::Auth,
            "OKX did not accept this API key. Check the key and its permissions.",
        ),
        // Clock: checked before anything else, so a write was not carried out.
        "50102" | "50112" | "60004" | "60006" => {
            let text = "OKX says this computer's clock is more than 30 seconds off. Set the clock to update automatically.";
            if write {
                BrokerError::new(ErrorKind::Rejected, format!("{text} Nothing was placed."))
            } else {
                BrokerError::new(ErrorKind::Transient, text)
            }
        }
        "50120" | "50030" | "50123" | "50035" => BrokerError::new(
            ErrorKind::Permission,
            "This API key lacks a permission for that. In OKX's API settings tick Read, and Trade to place orders.",
        ),
        "50011" | "50013" | "50040" | "50061" => rate_limited(),
        // Faults. On a write the order may exist.
        "50001" | "50004" | "50005" | "50026" | "51054" | "51149" => {
            if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "OKX could not say what became of the request. It may have been carried out.",
                )
            } else {
                BrokerError::new(
                    ErrorKind::Transient,
                    "OKX is busy or unavailable. Try again.",
                )
            }
        }
        // A reused client id: the earlier order may be this very one.
        "51016" | "51011" => {
            if write {
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "OKX says this order's id is already in use, very likely by this very order. It is being looked up.",
                )
            } else {
                BrokerError::new(ErrorKind::Invalid, "OKX says that id is already in use.")
            }
        }
        // The order is not live (any more, or never was).
        "51400" | "51401" | "51402" | "51503" | "51603" => {
            BrokerError::new(ErrorKind::NotFound, "OKX has no such open order.")
        }
        // The account, not the order.
        "50007" | "50008" | "50009" | "50012" | "50027" | "50028" | "50029" | "50032" | "50033"
        | "50051" | "50052" | "50059" | "50060" | "51024" | "51155" => BrokerError::new(
            ErrorKind::Rejected,
            format!("OKX does not let this account do that: {}.", echo(msg)),
        ),
        // Malformed requests: decided before anything was carried out.
        "50000" | "50002" | "50006" | "50014" | "50015" | "50016" | "50024" | "50115" => {
            BrokerError::new(
                ErrorKind::Rejected,
                format!("OKX refused the request: {}.", echo(msg)),
            )
        }
        _ if (51000..52000).contains(&number) => {
            if write {
                BrokerError::new(
                    ErrorKind::Rejected,
                    format!("OKX refused the order: {}.", echo(msg)),
                )
            } else {
                BrokerError::new(
                    ErrorKind::Invalid,
                    format!("OKX refused the request: {}.", echo(msg)),
                )
            }
        }
        _ if write => BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "OKX could not say what became of the request. It may have been carried out.",
        ),
        _ => BrokerError::new(ErrorKind::Invalid, "OKX refused the request."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(code: &str, write: bool) -> ErrorKind {
        classify(code, "some reason.", write).kind
    }

    #[test]
    fn credentials_permissions_and_limits_are_told_apart() {
        for code in [
            "50111", "50119", "60005", "60032", "50113", "60007", "50105", "60024", "50110",
            "50121", "50101", "50100",
        ] {
            assert_eq!(kind(code, false), ErrorKind::Auth, "{code}");
            assert_eq!(kind(code, true), ErrorKind::Auth, "{code}");
        }
        for code in ["50120", "50030", "50123", "50035"] {
            assert_eq!(kind(code, true), ErrorKind::Permission, "{code}");
        }
        for code in ["50011", "50013", "50040", "50061"] {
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
    /// `Rejected`; a timeout, an outage or a code never seen on a write may have placed the order.
    #[test]
    fn a_write_is_a_refusal_only_when_okx_named_one() {
        for code in [
            "51008", "51020", "51121", "51150", "51001", "51006", "51000", "51201", "51111",
            "51155", "50014", "50102",
        ] {
            assert_eq!(kind(code, true), ErrorKind::Rejected, "{code}");
        }
        for code in [
            "50001", "50004", "50026", "51054", "51149", "51016", "51011", "59999", "", "abc",
        ] {
            assert_eq!(kind(code, true), ErrorKind::OutcomeUnknown, "{code:?}");
        }
    }

    #[test]
    fn a_read_that_hits_a_fault_is_worth_repeating() {
        for code in ["50001", "50004", "50026", "51054", "50102"] {
            assert_eq!(kind(code, false), ErrorKind::Transient, "{code}");
        }
        assert_eq!(kind("59999", false), ErrorKind::Invalid);
        assert_eq!(kind("51603", false), ErrorKind::NotFound);
        assert_eq!(kind("51400", true), ErrorKind::NotFound);
        assert_eq!(kind("51503", true), ErrorKind::NotFound);
    }

    #[test]
    fn a_refusal_carries_okxs_reason_as_a_sentence() {
        let error = classify("51008", "Order failed. Insufficient USDT balance.", true);
        assert_eq!(
            error.to_string(),
            "OKX refused the order: Order failed. Insufficient USDT balance."
        );
        assert_eq!(error.code.as_deref(), Some("51008"));
        let blank = classify("51020", "", true);
        assert_eq!(
            blank.to_string(),
            "OKX refused the order: no reason was given."
        );
    }

    #[test]
    fn okxs_text_is_flattened_and_cut() {
        let long = format!("a\nb\t{}", "x".repeat(500));
        let shown = echo(&long);
        assert!(!shown.contains('\n') && !shown.contains('\t'));
        assert_eq!(shown.chars().count(), ECHO_LIMIT);
    }
}
