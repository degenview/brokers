//! Bitget request signing.
//!
//! Every private REST request carries `ACCESS-KEY`, `ACCESS-SIGN`, `ACCESS-TIMESTAMP` and
//! `ACCESS-PASSPHRASE`. The signature is the base64 of
//!
//! ```text
//! HMAC-SHA256( key = secret key as text,
//!              message = timestamp + METHOD + path + ("?" + query) + body )
//! ```
//!
//! with the timestamp in milliseconds. For a `GET` the query is signed as it is sent; for a `POST`
//! the body is the exact JSON text sent, so what is signed and what is sent cannot differ. The
//! private WebSocket logs in with the same kind of signature over
//! `timestamp + "GET" + "/user/verify"`, the timestamp in whole seconds (see [`BitgetSigner::login`]).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::hmac;

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::Result;

/// The server's time and the public market data need no key and no signature.
pub fn is_public(path: &str) -> bool {
    path.starts_with("/api/v2/public/") || path.starts_with("/api/v3/market/")
}

pub struct BitgetSigner {
    api_key: String,
    passphrase: String,
    key: hmac::Key,
    clock: Arc<dyn Clock>,
    /// Bitget's time minus this computer's, in milliseconds.
    offset_ms: AtomicI64,
    /// Demo trading: every request says so.
    demo: bool,
}

/// The header that puts a request on demo trading.
const DEMO_HEADER: (&str, &str) = ("paptrading", "1");

impl fmt::Debug for BitgetSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitgetSigner")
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

impl BitgetSigner {
    pub fn new(api_key: &str, secret_key: &str, passphrase: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            api_key: api_key.trim().to_owned(),
            passphrase: passphrase.trim().to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA256, secret_key.trim().as_bytes()),
            clock,
            offset_ms: AtomicI64::new(0),
            demo: false,
        }
    }

    /// The signer of a demo trading key.
    pub fn demo(mut self, demo: bool) -> Self {
        self.demo = demo;
        self
    }

    /// Records how far this computer's clock is from Bitget's.
    pub fn set_offset(&self, offset_ms: i64) {
        self.offset_ms.store(offset_ms, Ordering::SeqCst);
    }

    /// Bitget's clock now, as far as it is known, in milliseconds.
    pub fn server_now_ms(&self) -> i64 {
        self.clock.now_ms() + self.offset_ms.load(Ordering::SeqCst)
    }

    /// The base64 HMAC-SHA256 of `payload`.
    pub fn sign(&self, payload: &str) -> String {
        STANDARD.encode(hmac::sign(&self.key, payload.as_bytes()).as_ref())
    }

    /// The text that is signed for one request.
    pub fn payload(timestamp: &str, method: &str, path: &str, query: &str, body: &str) -> String {
        let question = if query.is_empty() { "" } else { "?" };
        format!("{timestamp}{method}{path}{question}{query}{body}")
    }

    /// The login of the private WebSocket, signed now.
    pub fn login(&self) -> Login {
        let timestamp = self.server_now_ms().div_euclid(1000).to_string();
        let sign = self.sign(&format!("{timestamp}GET/user/verify"));
        Login {
            api_key: self.api_key.clone(),
            passphrase: self.passphrase.clone(),
            timestamp,
            sign,
        }
    }
}

impl RequestSigner for BitgetSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        // Demo trading has its own markets, so the public reads ask for them too.
        let demo = self
            .demo
            .then(|| (DEMO_HEADER.0.to_owned(), DEMO_HEADER.1.to_owned()));
        if is_public(request.path) {
            return Ok(demo.into_iter().collect());
        }
        let timestamp = self.server_now_ms().to_string();
        let sign = self.sign(&Self::payload(
            &timestamp,
            request.method,
            request.path,
            request.query,
            request.body,
        ));
        let mut headers = vec![
            ("ACCESS-KEY".to_owned(), self.api_key.clone()),
            ("ACCESS-SIGN".to_owned(), sign),
            ("ACCESS-TIMESTAMP".to_owned(), timestamp),
            ("ACCESS-PASSPHRASE".to_owned(), self.passphrase.clone()),
            ("locale".to_owned(), "en-US".to_owned()),
        ];
        headers.extend(demo);
        Ok(headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SystemClock;

    #[test]
    fn the_signed_text_is_time_method_path_query_and_body() {
        assert_eq!(
            BitgetSigner::payload(
                "16273667805456",
                "GET",
                "/api/v3/account/fee-rate",
                "category=SPOT&symbol=BTCUSDT",
                ""
            ),
            "16273667805456GET/api/v3/account/fee-rate?category=SPOT&symbol=BTCUSDT"
        );
        assert_eq!(
            BitgetSigner::payload("1", "POST", "/api/v3/trade/cancel-order", "", "{}"),
            "1POST/api/v3/trade/cancel-order{}"
        );
    }

    #[test]
    fn the_signature_is_base64_hmac_sha256() {
        // printf '1GET/a' | openssl dgst -sha256 -hmac secret -binary | base64
        let signer = BitgetSigner::new("k", "secret", "p", Arc::new(SystemClock));
        assert_eq!(
            signer.sign("1GET/a"),
            "x4jncQ/LrJPzLiaXZ1t6GpKO948lf79e/XyeoeR/3ZI="
        );
        assert!(!format!("{signer:?} {:?}", signer.login()).contains("secret"));
    }
}
