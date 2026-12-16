//! Bitvavo request signing.
//!
//! Every private REST request carries four headers: `Bitvavo-Access-Key` (the API key),
//! `Bitvavo-Access-Timestamp` (Unix milliseconds), `Bitvavo-Access-Window` (how long Bitvavo may
//! take to receive it, milliseconds) and `Bitvavo-Access-Signature`, the lower-case hex of
//!
//! ```text
//! HMAC-SHA256( key = the API secret as text,
//!              message = timestamp + METHOD + "/v2" path with its query + body )
//! ```
//!
//! The body is the exact JSON text sent (see [`crate::auth::RequestParts::body`]), empty for a
//! `GET` and a `DELETE`, so what is signed and what is sent cannot differ. The query is part of
//! the signed path, as sent: that is how Bitvavo's own libraries sign it (the documentation names
//! only the path; `docs/bitvavo.md` lists this as read, not tested with a key).
//!
//! The timestamp must be within the window of Bitvavo's clock, so it is this computer's clock
//! corrected by the offset measured against `GET /v2/time` when connecting.
//!
//! The WebSocket authenticates with a message carrying the key, a timestamp and a signature over
//! `timestamp + "GET" + "/v2/websocket"` (see [`BitvavoSigner::websocket_login`]).
//!
//! Public endpoints (markets, time, prices) are sent without any header: Bitvavo counts an
//! unauthenticated request against the address, not the key, which keeps the key's allowance for
//! orders.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ring::hmac;

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::Result;

pub const HEADER_KEY: &str = "Bitvavo-Access-Key";
pub const HEADER_SIGNATURE: &str = "Bitvavo-Access-Signature";
pub const HEADER_TIMESTAMP: &str = "Bitvavo-Access-Timestamp";
pub const HEADER_WINDOW: &str = "Bitvavo-Access-Window";

/// How long Bitvavo may take to receive a request, in milliseconds (its default, restated so the
/// request says what it assumes).
pub const WINDOW_MS: u64 = 10_000;

/// Paths that need no key: Bitvavo's public market data.
pub fn is_public(path: &str) -> bool {
    let path = path.strip_prefix("/v2").unwrap_or(path);
    path == "/time" || path == "/markets" || path == "/assets" || path.starts_with("/ticker/")
}

pub struct BitvavoSigner {
    api_key: String,
    key: hmac::Key,
    clock: Arc<dyn Clock>,
    /// Bitvavo's time minus this computer's, in milliseconds.
    offset_ms: AtomicI64,
    /// This computer's clock when the offset was measured; zero when it never was.
    measured_ms: AtomicI64,
}

impl fmt::Debug for BitvavoSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitvavoSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

/// What the WebSocket's authenticate message carries.
#[derive(Clone, Eq, PartialEq)]
pub struct Login {
    pub api_key: String,
    pub timestamp: i64,
    pub signature: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login")
            .field("timestamp", &self.timestamp)
            .finish_non_exhaustive()
    }
}

impl BitvavoSigner {
    pub fn new(api_key: &str, api_secret: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            api_key: api_key.trim().to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA256, api_secret.trim().as_bytes()),
            clock,
            offset_ms: AtomicI64::new(0),
            measured_ms: AtomicI64::new(0),
        }
    }

    /// Records how far this computer's clock is from Bitvavo's, as of now.
    pub fn set_offset(&self, offset_ms: i64) {
        self.offset_ms.store(offset_ms, Ordering::SeqCst);
        self.measured_ms
            .store(self.clock.now_ms().max(1), Ordering::SeqCst);
    }

    /// This computer's clock, which is what a timestamp the application kept was made with.
    pub fn local_now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// How long ago the offset was measured, in milliseconds; `i64::MAX` if it never was. A
    /// computer's clock is stepped by time sync, sleep and wake, so an old offset is not trusted.
    pub fn offset_age_ms(&self) -> i64 {
        match self.measured_ms.load(Ordering::SeqCst) {
            0 => i64::MAX,
            at => self.clock.now_ms().saturating_sub(at).max(0),
        }
    }

    /// A time kept on this computer's clock (an order's creation, as the application stored it),
    /// as Bitvavo's clock reads it. Bitvavo filters its lists by its own times, so a window made
    /// from a local time without this is wrong by as much as the two clocks differ.
    pub fn to_server_ms(&self, local_ms: i64) -> i64 {
        local_ms.saturating_add(self.offset_ms.load(Ordering::SeqCst))
    }

    /// Bitvavo's clock now, as far as it is known, in milliseconds.
    pub fn server_now_ms(&self) -> i64 {
        self.clock.now_ms() + self.offset_ms.load(Ordering::SeqCst)
    }

    /// The API key, which names the account in no other way (see `connection.rs`).
    pub(super) fn api_key(&self) -> &str {
        &self.api_key
    }

    /// The lower-case hex HMAC-SHA256 of `payload`.
    pub fn sign(&self, payload: &str) -> String {
        hex(hmac::sign(&self.key, payload.as_bytes()).as_ref())
    }

    /// The login of the WebSocket, signed now.
    pub fn websocket_login(&self) -> Login {
        let timestamp = self.server_now_ms();
        Login {
            api_key: self.api_key.clone(),
            timestamp,
            signature: self.sign(&format!("{timestamp}GET/v2/websocket")),
        }
    }

    /// The four REST headers for a request made at `timestamp`.
    fn rest_headers(&self, timestamp: i64, request: &RequestParts<'_>) -> Vec<(String, String)> {
        let path = if request.query.is_empty() {
            request.path.to_owned()
        } else {
            format!("{}?{}", request.path, request.query)
        };
        let payload = format!("{timestamp}{}{path}{}", request.method, request.body);
        vec![
            (HEADER_KEY.to_owned(), self.api_key.clone()),
            (HEADER_SIGNATURE.to_owned(), self.sign(&payload)),
            (HEADER_TIMESTAMP.to_owned(), timestamp.to_string()),
            (HEADER_WINDOW.to_owned(), WINDOW_MS.to_string()),
        ]
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl RequestSigner for BitvavoSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        if is_public(request.path) {
            return Ok(Vec::new());
        }
        Ok(self.rest_headers(self.server_now_ms(), request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SystemClock;

    struct Fixed(i64);
    impl Clock for Fixed {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    fn signer(secret: &str) -> BitvavoSigner {
        BitvavoSigner::new("KEY", secret, Arc::new(SystemClock))
    }

    #[test]
    fn the_documented_rest_signature_is_reproduced() {
        // Bitvavo's own worked example (docs.bitvavo.com, "Create a signature"), read 2026-12-16.
        let body = r#"{"market":"BTC-EUR","side":"buy","price":"5000","amount":"1.23","orderType":"limit"}"#;
        assert_eq!(
            signer("bitvavo").sign(&format!("1548172481125POST/v2/order{body}")),
            "44d022723a20973a18f7ee97398b9fdd405d2d019c8d39e24b8cc0dcb39ca016"
        );
    }

    #[test]
    fn the_documented_websocket_signature_is_reproduced() {
        assert_eq!(
            signer("bitvavo").sign("1548175200641GET/v2/websocket"),
            "653fc0505431c63a043273da4bd2f0927eae83948d796084f313e5d1131b0d6f"
        );
    }

    #[test]
    fn the_headers_sign_the_path_the_query_and_the_body_as_sent() {
        let signer =
            BitvavoSigner::new("  KEY  ", " bitvavo\n", Arc::new(Fixed(1_548_172_481_125)));
        let body = r#"{"market":"BTC-EUR","side":"buy","price":"5000","amount":"1.23","orderType":"limit"}"#;
        let post = RequestParts {
            method: "POST",
            host: "api.bitvavo.com",
            path: "/v2/order",
            query: "",
            body,
        };
        let headers = signer.headers(&post).unwrap();
        assert_eq!(
            headers,
            vec![
                ("Bitvavo-Access-Key".to_owned(), "KEY".to_owned()),
                (
                    "Bitvavo-Access-Signature".to_owned(),
                    "44d022723a20973a18f7ee97398b9fdd405d2d019c8d39e24b8cc0dcb39ca016".to_owned()
                ),
                (
                    "Bitvavo-Access-Timestamp".to_owned(),
                    "1548172481125".to_owned()
                ),
                ("Bitvavo-Access-Window".to_owned(), "10000".to_owned()),
            ]
        );
        // The query is signed with its `?`, and a different query is another signature.
        let get = |query| RequestParts {
            method: "GET",
            host: "api.bitvavo.com",
            path: "/v2/order",
            query,
            body: "",
        };
        let signature = |parts: &RequestParts<'_>| signer.headers(parts).unwrap()[1].1.clone();
        assert_eq!(
            signature(&get("market=BTC-EUR&orderId=a")),
            signer.sign("1548172481125GET/v2/order?market=BTC-EUR&orderId=a")
        );
        assert_ne!(
            signature(&get("market=BTC-EUR&orderId=a")),
            signature(&get("market=BTC-EUR&orderId=b"))
        );
    }

    #[test]
    fn public_paths_carry_no_header_and_private_ones_always_do() {
        let signer = signer("s");
        for path in [
            "/v2/time",
            "/v2/markets",
            "/v2/assets",
            "/v2/ticker/book",
            "/v2/ticker/price",
        ] {
            let parts = RequestParts {
                method: "GET",
                host: "h",
                path,
                query: "",
                body: "",
            };
            assert!(signer.headers(&parts).unwrap().is_empty(), "{path}");
        }
        for path in [
            "/v2/balance",
            "/v2/order",
            "/v2/ordersOpen",
            "/v2/account/fees",
            "/v2/trades",
        ] {
            assert!(!is_public(path), "{path}");
        }
    }

    #[test]
    fn the_offset_moves_the_timestamp_and_the_login_is_signed_with_it() {
        let signer = BitvavoSigner::new("KEY", "bitvavo", Arc::new(Fixed(1_000)));
        signer.set_offset(5_000);
        assert_eq!(signer.server_now_ms(), 6_000);
        let login = signer.websocket_login();
        assert_eq!(login.timestamp, 6_000);
        assert_eq!(
            login.signature,
            signer.sign(&format!("{}GET/v2/websocket", login.timestamp))
        );
        assert_eq!(login.api_key, "KEY");
    }

    #[test]
    fn debug_shows_neither_the_key_nor_the_signature() {
        let signer = BitvavoSigner::new("THE-API-KEY", "the-api-secret", Arc::new(SystemClock));
        let shown = format!("{signer:?} {:?}", signer.websocket_login());
        assert!(!shown.contains("THE-API-KEY") && !shown.contains("the-api-secret"));
        assert!(!shown.contains(&signer.websocket_login().signature));
    }
}
