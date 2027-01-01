//! Hyperliquid's two endpoints and what their answers mean.
//!
//! `POST /info` reads: anybody may read any account, so nothing is signed. `POST /exchange` acts:
//! the action is signed in the body (see [`super::wallet`]). Its answer is `{"status": "ok",
//! "response": ...}` or `{"status": "err", "response": "text"}`, both with HTTP 200.
//!
//! An `err` is an answer about the action as a whole, given before any part of it is carried out
//! (the reference: errors that follow from the payload are "returned earlier as part of
//! pre-validation"), so it is a refusal. The exceptions are texts that say the action or its
//! client id was seen before: the first one may be live, so those leave the outcome open.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;

use super::action::Node;
use super::wallet::{Address, ApiWallet, Chain, Envelope};
use crate::adapter::{Clock, Env};
use crate::auth::{RequestParts, RequestSigner};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::scrub::Scrubber;

const INFO: &str = "/info";
const EXCHANGE: &str = "/exchange";
/// The longest text of Hyperliquid's that is repeated in an error.
const ECHO_LIMIT: usize = 160;

/// The exchange takes no header of ours: reads are public and an action is signed in its body.
struct NoHeaders;

impl RequestSigner for NoHeaders {
    fn headers(&self, _request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
}

/// What signs, and for whom.
pub struct Signer {
    pub wallet: ApiWallet,
    pub chain: Chain,
    /// Set when the account is a sub-account: the wallet was approved by its master.
    pub sub_account: Option<Address>,
}

pub struct Api {
    http: HttpClient,
    clock: Arc<dyn Clock>,
    /// A time the exchange stated, and the uptime then. Counted on from by elapsed time, not by
    /// this computer's clock: that can be set while an order is on its way, and the time after which
    /// the exchange must refuse the order would move with it.
    stated: Mutex<Option<(i64, i64)>>,
    last_nonce: Mutex<u64>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unsigned(ms: i64) -> u64 {
    u64::try_from(ms).unwrap_or(0)
}

pub fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Hyperliquid sent {what} that could not be read."),
    )
}

impl Api {
    /// `secrets` are the texts that must not appear in an error.
    pub fn new<'a>(
        base_url: &str,
        env: &Env,
        gap: Duration,
        secrets: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        Self {
            http: HttpClient::new(
                base_url,
                Arc::new(NoHeaders),
                Scrubber::new(secrets),
                gap,
                Arc::clone(env.network()),
            ),
            clock: Arc::clone(&env.clock),
            stated: Mutex::new(None),
            last_nonce: Mutex::new(0),
        }
    }

    pub fn scrubber(&self) -> Scrubber {
        self.http.scrubber().clone()
    }

    /// Learns the exchange's time from one it stated in answer to a request sent at the
    /// uptime `asked`.
    pub fn set_server_time(&self, server_ms: i64, asked: i64) {
        if server_ms > 0 {
            let took = self.uptime_ms().saturating_sub(asked);
            *lock(&self.stated) = Some((server_ms, asked + took / 2));
        }
    }

    pub fn uptime_ms(&self) -> i64 {
        self.clock.uptime_ms()
    }

    /// The exchange's time now. `Err` while it has stated none: this computer's clock is no stand-in,
    /// since an order would live as long as that clock is wrong.
    pub fn server_now_ms(&self) -> Result<i64> {
        let (time, at) = (*lock(&self.stated)).ok_or_else(|| {
            BrokerError::invalid(
                "Hyperliquid has not said what time it is there. Nothing was sent.",
            )
        })?;
        Ok(time.saturating_add(self.uptime_ms().saturating_sub(at)))
    }

    /// A time of this computer's clock in the exchange's, if that clock was not set since.
    pub fn as_server_ms(&self, local_ms: i64) -> Result<i64> {
        let ago = self.clock.now_ms().saturating_sub(local_ms);
        Ok(self.server_now_ms()?.saturating_sub(ago))
    }

    /// A read. Repeated on a transient failure. `what` names the answer in an error.
    pub fn info<T: DeserializeOwned>(&self, request: &Value, what: &str) -> Result<T> {
        let answer = self
            .http
            .post_read(INFO, request)
            .map_err(|error| self.refine(error, false))?;
        serde_json::from_value(answer).map_err(|_| unreadable(what))
    }

    /// The nonce of the next action: the exchange's time, and never one used before.
    fn next_nonce(&self) -> Result<u64> {
        let now = unsigned(self.server_now_ms()?);
        let mut last = lock(&self.last_nonce);
        *last = now.max(*last + 1);
        Ok(*last)
    }

    /// Signs an action and sends it, once. The exchange refuses it after `expires_ms` (its own
    /// time), so a request that got stuck on the way cannot surprise anybody. The `response` of
    /// the answer.
    pub fn act(&self, signer: &Signer, action: &Node, expires_ms: Option<i64>) -> Result<Value> {
        let nonce = self.next_nonce()?;
        let envelope = Envelope {
            nonce,
            sub_account: signer.sub_account,
            expires_after: expires_ms.map(unsigned),
        };
        let signature = signer.wallet.sign(signer.chain, action, &envelope);
        self.http.scrubber().learn(&signature.r);
        self.http.scrubber().learn(&signature.s);
        let account = envelope
            .sub_account
            .map_or_else(|| "null".to_owned(), |a| format!("\"{a}\""));
        let expires = envelope
            .expires_after
            .map_or_else(|| "null".to_owned(), |time| time.to_string());
        let body = format!(
            r#"{{"action":{},"nonce":{nonce},"signature":{{"r":"{}","s":"{}","v":{}}},"vaultAddress":{account},"expiresAfter":{expires}}}"#,
            action.json(),
            signature.r,
            signature.s,
            signature.v,
        );
        let answer = self
            .http
            .post_text(EXCHANGE, &body)
            .map_err(|error| self.refine(error, true))?;
        match answer.get("status").and_then(Value::as_str) {
            Some("ok") => Ok(answer.get("response").cloned().unwrap_or(Value::Null)),
            Some("err") => {
                let text = answer
                    .get("response")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Err(self.clean(refusal(text)))
            }
            _ => Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Hyperliquid sent a reply to the request that could not be read. It may have been carried out.",
            )),
        }
    }

    /// An HTTP error in terms of this exchange, where there is nothing like an API key to refuse.
    /// `write` says whether the request was an action.
    fn refine(&self, error: BrokerError, write: bool) -> BrokerError {
        let error = match error.kind {
            ErrorKind::Auth | ErrorKind::Permission => BrokerError {
                user_text: "Hyperliquid refused the connection from this computer. It may not serve this address or region.".to_owned(),
                ..error
            },
            // Whoever answered that is not the exchange as this adapter knows it: it is no word on
            // what became of an action.
            ErrorKind::NotFound if write => BrokerError {
                kind: ErrorKind::OutcomeUnknown,
                user_text: "Hyperliquid gave an unexpected answer. The request may or may not have been carried out.".to_owned(),
                ..error
            },
            ErrorKind::NotFound => BrokerError {
                kind: ErrorKind::Invalid,
                user_text: "Hyperliquid could not find that.".to_owned(),
                ..error
            },
            _ => error,
        };
        self.clean(error)
    }

    /// An error with every credential and signature taken out.
    fn clean(&self, mut error: BrokerError) -> BrokerError {
        let scrubber = self.http.scrubber();
        error.user_text = scrubber.scrub(&error.user_text);
        error.detail = scrubber.scrub(&error.detail);
        error
    }
}

/// Hyperliquid's own text, for a sentence: on one line, shortened, without its final full stop.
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

/// What a refusal says, whether it is about the whole action or about one order in it.
pub fn refusal(text: &str) -> BrokerError {
    let lower = text.to_lowercase();
    let has = |part: &str| lower.contains(part);
    let error = if has("does not exist") && has("wallet")
        || has("must deposit before performing actions")
    {
        // The signer is not known: never approved, revoked, or expired.
        BrokerError::new(
            ErrorKind::Auth,
            "Hyperliquid does not accept this API wallet (any more). It may have expired or been removed. Create a new one and connect again.",
        )
    } else if has("duplicate") || has("cloid") || has("client order id") {
        BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Hyperliquid says it has seen this order before. It must be looked up.",
        )
    } else {
        BrokerError::new(
            ErrorKind::Rejected,
            format!("Hyperliquid refused it: {}.", echo(text)),
        )
    };
    error.with_detail(format!("Hyperliquid said: {}", echo(text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ManualClock;

    fn api(clock: Arc<ManualClock>) -> Api {
        let env = Env::default().with_clock(clock);
        Api::new("http://127.0.0.1:9", &env, Duration::ZERO, [])
    }

    #[test]
    fn a_refusal_is_told_from_a_dead_key_and_from_an_order_seen_before() {
        for (text, kind) in [
            (
                "User or API Wallet 0x0123456789012345678901234567890123456789 does not exist.",
                ErrorKind::Auth,
            ),
            (
                "Must deposit before performing actions. User: 0x0123",
                ErrorKind::Auth,
            ),
            (
                "Order must have minimum value of 10 USDC.",
                ErrorKind::Rejected,
            ),
            (
                "Order has insufficient spot balance to trade",
                ErrorKind::Rejected,
            ),
            (
                "Order could not immediately match against any resting orders.",
                ErrorKind::Rejected,
            ),
            ("", ErrorKind::Rejected),
            (
                "Invalid nonce: duplicate nonce 1700000000000",
                ErrorKind::OutcomeUnknown,
            ),
            ("Order with that cloid exists", ErrorKind::OutcomeUnknown),
        ] {
            assert_eq!(refusal(text).kind, kind, "{text}");
        }
        assert_eq!(
            refusal("Price must be divisible by\n tick size. asset=1.").to_string(),
            "Hyperliquid refused it: Price must be divisible by tick size. asset=1."
        );
    }

    #[test]
    fn a_nonce_is_the_exchanges_time_and_is_never_used_twice() {
        let clock = Arc::new(ManualClock::new(0));
        let api = api(Arc::clone(&clock));
        let stated = clock.now_ms() + 90_000;
        api.set_server_time(stated, api.uptime_ms());
        let first = api.next_nonce().unwrap();
        assert!((0..5_000).contains(&(first - unsigned(stated))));
        let mut last = first;
        for _ in 0..50 {
            let next = api.next_nonce().unwrap();
            assert!(next > last);
            last = next;
        }
    }

    /// Setting this computer's clock, an hour either way, moves neither the exchange's time nor
    /// anything made from it.
    #[test]
    fn the_exchanges_time_does_not_follow_this_computers_clock() {
        let clock = Arc::new(ManualClock::new(0));
        let api = api(Arc::clone(&clock));
        // Nothing stated yet: this computer's clock is not taken for it, and nothing is signed.
        assert!(api.server_now_ms().is_err() && api.as_server_ms(0).is_err());
        assert_eq!(api.next_nonce().unwrap_err().kind, ErrorKind::Invalid);
        let now = || api.server_now_ms().unwrap();
        let stated = clock.now_ms() + 90_000;
        api.set_server_time(stated, api.uptime_ms());
        for step in [3_600_000, -7_200_000] {
            clock.set_ahead(step);
            assert!((0..5_000).contains(&(now() - stated)), "{step}");
            // A local time is as long ago in the exchange's time as it is here.
            let ago = now() - api.as_server_ms(clock.now_ms() - 60_000).unwrap();
            assert!((59_000..61_000).contains(&ago), "{ago}");
        }
        // An answer that states no time teaches nothing.
        api.set_server_time(0, api.uptime_ms());
        assert!(now() >= stated);
    }
}
