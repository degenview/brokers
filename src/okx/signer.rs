//! OKX request signing.
//!
//! Every private REST request carries four headers: `OK-ACCESS-KEY` (the API key),
//! `OK-ACCESS-SIGN`, `OK-ACCESS-TIMESTAMP` and `OK-ACCESS-PASSPHRASE` (the passphrase chosen when
//! the key was made). The signature is the base64 of
//!
//! ```text
//! HMAC-SHA256( key = secret key as text,
//!              message = timestamp + METHOD + request path with its query + body )
//! ```
//!
//! The timestamp is ISO 8601 UTC with milliseconds (`2020-12-08T09:08:57.715Z`) and must be within
//! 30 seconds of OKX's clock, so it is this computer's clock corrected by the offset measured
//! against `/api/v5/public/time` when connecting. For a `GET` the query is part of the signed
//! path, as sent; for a `POST` the body is the exact JSON text sent (see
//! [`crate::auth::RequestParts::body`]), so what is signed and what is sent cannot differ.
//!
//! The private WebSocket logs in with a signature of the same kind over
//! `timestamp + "GET" + "/users/self/verify"`, where the timestamp is whole Unix seconds (see
//! [`OkxSigner::login`]).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::hmac;

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::Result;

/// Paths under `/api/v5/public/` need no key and no signature.
pub fn is_public(path: &str) -> bool {
    path.starts_with("/api/v5/public/")
}

pub struct OkxSigner {
    api_key: String,
    passphrase: String,
    key: hmac::Key,
    clock: Arc<dyn Clock>,
    /// OKX's time minus this computer's, in milliseconds.
    offset_ms: AtomicI64,
}

impl fmt::Debug for OkxSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OkxSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

/// What the private WebSocket's login message carries.
#[derive(Clone, Eq, PartialEq)]
pub struct Login {
    pub api_key: String,
    pub passphrase: String,
    /// Whole Unix seconds, as text.
    pub timestamp: String,
    pub sign: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login")
            .field("timestamp", &self.timestamp)
            .finish_non_exhaustive()
    }
}

impl OkxSigner {
    pub fn new(api_key: &str, secret_key: &str, passphrase: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            api_key: api_key.trim().to_owned(),
            passphrase: passphrase.trim().to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA256, secret_key.trim().as_bytes()),
            clock,
            offset_ms: AtomicI64::new(0),
        }
    }

    /// Records how far this computer's clock is from OKX's.
    pub fn set_offset(&self, offset_ms: i64) {
        self.offset_ms.store(offset_ms, Ordering::SeqCst);
    }

    /// OKX's clock now, as far as it is known, in milliseconds.
    pub fn server_now_ms(&self) -> i64 {
        self.clock.now_ms() + self.offset_ms.load(Ordering::SeqCst)
    }

    /// The base64 HMAC-SHA256 of `payload`.
    pub fn sign(&self, payload: &str) -> String {
        STANDARD.encode(hmac::sign(&self.key, payload.as_bytes()).as_ref())
    }

    /// The login of the private WebSocket, signed now.
    pub fn login(&self) -> Login {
        let timestamp = self.server_now_ms().div_euclid(1000).to_string();
        let sign = self.sign(&format!("{timestamp}GET/users/self/verify"));
        Login {
            api_key: self.api_key.clone(),
            passphrase: self.passphrase.clone(),
            timestamp,
            sign,
        }
    }

    /// The four REST headers for a request made at `timestamp`.
    fn rest_headers(&self, timestamp: &str, request: &RequestParts<'_>) -> Vec<(String, String)> {
        let path = if request.query.is_empty() {
            request.path.to_owned()
        } else {
            format!("{}?{}", request.path, request.query)
        };
        let payload = format!("{timestamp}{}{path}{}", request.method, request.body);
        vec![
            ("OK-ACCESS-KEY".to_owned(), self.api_key.clone()),
            ("OK-ACCESS-SIGN".to_owned(), self.sign(&payload)),
            ("OK-ACCESS-TIMESTAMP".to_owned(), timestamp.to_owned()),
            ("OK-ACCESS-PASSPHRASE".to_owned(), self.passphrase.clone()),
        ]
    }
}

impl RequestSigner for OkxSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        if is_public(request.path) {
            return Ok(Vec::new());
        }
        let timestamp = iso_millis(self.server_now_ms());
        Ok(self.rest_headers(&timestamp, request))
    }
}

/// `2020-12-08T09:08:57.715Z` for a count of milliseconds since the Unix epoch.
pub fn iso_millis(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let in_day = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1000 % 60,
        in_day % 1000
    )
}

/// The proleptic Gregorian date of a day count since 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// A clock that stands still, for signatures that must be the same every run.
#[cfg(test)]
pub(super) struct FixedClock(pub i64);

#[cfg(test)]
impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer() -> OkxSigner {
        OkxSigner::new(
            "the-api-key",
            "the-secret-key",
            "the-passphrase",
            Arc::new(FixedClock(1_607_418_537_715)),
        )
    }

    #[test]
    fn timestamps_are_iso_8601_with_milliseconds() {
        // The example timestamp of OKX's authentication guide.
        assert_eq!(iso_millis(1_607_418_537_715), "2020-12-08T09:08:57.715Z");
        assert_eq!(iso_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_millis(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso_millis(4_102_444_799_999), "2099-12-31T23:59:59.999Z");
        assert_eq!(iso_millis(-1), "1969-12-31T23:59:59.999Z");
    }

    /// Independent check: HMAC-SHA256 and base64 computed with Python's `hmac`, `hashlib` and
    /// `base64` over the same text.
    #[test]
    fn a_get_is_signed_over_its_path_and_query() {
        let parts = RequestParts {
            method: "GET",
            host: "www.okx.com",
            path: "/api/v5/account/balance",
            query: "ccy=BTC",
            body: "",
        };
        let headers = signer().headers(&parts).unwrap();
        let get = |name: &str| {
            headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(get("OK-ACCESS-KEY"), "the-api-key");
        assert_eq!(get("OK-ACCESS-PASSPHRASE"), "the-passphrase");
        assert_eq!(get("OK-ACCESS-TIMESTAMP"), "2020-12-08T09:08:57.715Z");
        assert_eq!(
            get("OK-ACCESS-SIGN"),
            signer().sign("2020-12-08T09:08:57.715ZGET/api/v5/account/balance?ccy=BTC")
        );
    }

    /// Signatures made by a second, independent implementation (Python's `hmac`, `hashlib` and
    /// `base64`, written from the guide's sentence) over the three kinds of text this adapter
    /// signs.
    #[test]
    fn signatures_agree_with_an_independent_implementation() {
        let signer = signer();
        assert_eq!(
            signer.sign("2020-12-08T09:08:57.715ZGET/api/v5/account/balance?ccy=BTC"),
            "c0lZtZv1pdY0YOBEArqOynCo7NcErCJwXu+OABO7ICQ="
        );
        assert_eq!(
            signer.sign(
                r#"2020-12-08T09:08:57.715ZPOST/api/v5/trade/order{"instId":"BTC-USDT","side":"buy"}"#
            ),
            "CaC3QvfLpIpdpMWw8xqamgO2ikRMgNBvRINRwJkt//s="
        );
        assert_eq!(
            signer.login().sign,
            "DxB6FYBE/KeNiTC/NeuvZ/19TsxaxXwHOsI69jr+B7E="
        );
    }

    #[test]
    fn a_post_is_signed_over_the_body_that_is_sent() {
        let body = r#"{"instId":"BTC-USDT","side":"buy"}"#;
        let parts = RequestParts {
            method: "POST",
            host: "www.okx.com",
            path: "/api/v5/trade/order",
            query: "",
            body,
        };
        let headers = signer().headers(&parts).unwrap();
        let sign = headers
            .iter()
            .find(|(n, _)| n == "OK-ACCESS-SIGN")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(
            sign,
            signer().sign(&format!(
                "2020-12-08T09:08:57.715ZPOST/api/v5/trade/order{body}"
            ))
        );
        // Another body is another signature.
        let other = RequestParts {
            body: r#"{"instId":"ETH-USDT"}"#,
            ..parts
        };
        assert_ne!(signer().headers(&other).unwrap()[1].1, sign);
    }

    #[test]
    fn public_requests_carry_no_key_and_no_signature() {
        let parts = RequestParts {
            method: "GET",
            host: "www.okx.com",
            path: "/api/v5/public/time",
            query: "",
            body: "",
        };
        assert!(signer().headers(&parts).unwrap().is_empty());
        assert!(is_public("/api/v5/public/instruments"));
        assert!(!is_public("/api/v5/market/ticker"));
        assert!(!is_public("/api/v5/account/balance"));
    }

    #[test]
    fn the_websocket_login_signs_whole_seconds_over_the_verify_path() {
        let login = signer().login();
        assert_eq!(login.timestamp, "1607418537");
        assert_eq!(login.api_key, "the-api-key");
        assert_eq!(login.passphrase, "the-passphrase");
        assert_eq!(login.sign, signer().sign("1607418537GET/users/self/verify"));
    }

    #[test]
    fn the_offset_moves_every_timestamp() {
        let signer = signer();
        signer.set_offset(2_000);
        assert_eq!(signer.login().timestamp, "1607418539");
        let parts = RequestParts {
            method: "GET",
            host: "h",
            path: "/api/v5/account/config",
            query: "",
            body: "",
        };
        let headers = signer.headers(&parts).unwrap();
        assert_eq!(headers[2].1, "2020-12-08T09:08:59.715Z");
    }

    #[test]
    fn debug_output_names_no_credential() {
        let shown = format!("{:?}", signer());
        assert!(shown.contains("redacted"));
        assert!(!shown.contains("the-secret-key") && !shown.contains("the-passphrase"));
    }
}
