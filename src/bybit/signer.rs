//! Bybit request signing (the v5 API): an HMAC-SHA256 of
//! `timestamp + api key + recv window + (query string | JSON body)`, keyed by the secret key and
//! sent as lower-case hex in `X-BAPI-SIGN`, with the key, the timestamp and the window in headers
//! of their own.
//!
//! A `GET` signs the query string exactly as it is sent; a `POST` signs the JSON body exactly as it
//! is sent (the client makes both texts once, see [`RequestParts`]). The timestamp is this
//! computer's clock corrected by the offset measured against Bybit's `/v5/market/time` when
//! connecting, so a clock that is a few seconds off does not make every order fail. Bybit accepts a
//! timestamp from `server time - window` up to one second ahead of its own clock.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ring::hmac;

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::Result;

/// How long Bybit may take to receive a request before refusing it (its default).
pub const RECV_WINDOW_MS: u64 = 5000;

/// Paths that need no key and no signature.
const PUBLIC_PATHS: [&str; 3] = [
    "/v5/market/time",
    "/v5/market/instruments-info",
    "/v5/market/tickers",
];

pub fn is_public(path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
}

pub struct BybitSigner {
    api_key: String,
    key: hmac::Key,
    clock: Arc<dyn Clock>,
    /// Bybit's time minus this computer's, in milliseconds.
    offset_ms: AtomicI64,
}

impl fmt::Debug for BybitSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BybitSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl BybitSigner {
    pub fn new(api_key: &str, secret_key: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            api_key: api_key.trim().to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA256, secret_key.trim().as_bytes()),
            clock,
            offset_ms: AtomicI64::new(0),
        }
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Records how far this computer's clock is from Bybit's.
    pub fn set_offset(&self, offset_ms: i64) {
        self.offset_ms.store(offset_ms, Ordering::SeqCst);
    }

    /// The time a request signed now carries.
    pub fn timestamp_ms(&self) -> i64 {
        self.clock.now_ms() + self.offset_ms.load(Ordering::SeqCst)
    }

    /// The lower-case hex HMAC-SHA256 of `payload`.
    pub fn sign(&self, payload: &str) -> String {
        let tag = hmac::sign(&self.key, payload.as_bytes());
        tag.as_ref().iter().fold(String::new(), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
    }

    /// The signature of a request made at `timestamp` over `parameters` (the query or the body).
    pub fn sign_request(&self, timestamp: i64, parameters: &str) -> String {
        self.sign(&format!(
            "{timestamp}{}{RECV_WINDOW_MS}{parameters}",
            self.api_key
        ))
    }

    /// The authentication of a private WebSocket connection: the expiry (a moment ahead of now)
    /// and the signature of `GET/realtime<expires>`.
    pub fn socket_auth(&self) -> (i64, String) {
        let expires = self.timestamp_ms() + 10_000;
        (expires, self.sign(&format!("GET/realtime{expires}")))
    }
}

impl RequestSigner for BybitSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        if is_public(request.path) {
            return Ok(Vec::new());
        }
        let timestamp = self.timestamp_ms();
        let parameters = if request.method.eq_ignore_ascii_case("GET") {
            request.query
        } else {
            request.body
        };
        Ok(vec![
            ("X-BAPI-API-KEY".to_owned(), self.api_key.clone()),
            ("X-BAPI-TIMESTAMP".to_owned(), timestamp.to_string()),
            ("X-BAPI-RECV-WINDOW".to_owned(), RECV_WINDOW_MS.to_string()),
            (
                "X-BAPI-SIGN".to_owned(),
                self.sign_request(timestamp, parameters),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SystemClock;

    fn signer() -> BybitSigner {
        BybitSigner::new("the-api-key", "the-secret", Arc::new(SystemClock))
    }

    // Bybit publishes the recipe (timestamp + key + window + query or body, HMAC-SHA256 as hex) but
    // no finished signature. These vectors were computed independently with `openssl dgst -sha256
    // -hmac` over the exact text the recipe describes.
    #[test]
    fn signatures_follow_the_published_recipe() {
        let documented = BybitSigner::new("XXXXXXXXXX", "secret", Arc::new(SystemClock));
        assert_eq!(
            documented.sign_request(1_658_384_314_791, "category=spot&symbol=BTCUSDT&limit=50"),
            "bfc993326da4f478eb2d03d6431acbe518da2418abdcb6b7a35557bab7fada02"
        );
        assert_eq!(
            signer().sign_request(
                1_658_384_314_791,
                r#"{"category":"spot","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","qty":"0.001","price":"90000"}"#
            ),
            "800469d4b7ccaee77759c537ab317a98525188625f7e14dae5716b403bd591c3"
        );
        // The WebSocket login signs `GET/realtime` and the expiry.
        assert_eq!(
            signer().sign("GET/realtime1662350400000"),
            "c23f59f497225a4188a1cc4e929e53b4cfb0a3f7c49592712786e87cc98f0038"
        );
    }

    #[test]
    fn a_get_signs_its_query_and_a_post_its_body() {
        let signer = signer();
        let get = RequestParts {
            method: "GET",
            host: "api.bybit.com",
            path: "/v5/order/realtime",
            query: "category=spot&limit=50",
            body: "",
        };
        let headers = signer.headers(&get).unwrap();
        let find = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .unwrap()
        };
        let stamp: i64 = find("X-BAPI-TIMESTAMP").parse().unwrap();
        assert_eq!(find("X-BAPI-API-KEY"), "the-api-key");
        assert_eq!(find("X-BAPI-RECV-WINDOW"), "5000");
        assert_eq!(
            find("X-BAPI-SIGN"),
            signer.sign_request(stamp, "category=spot&limit=50")
        );
        let post = RequestParts {
            method: "POST",
            path: "/v5/order/create",
            query: "",
            body: r#"{"category":"spot"}"#,
            ..get
        };
        let headers = signer.headers(&post).unwrap();
        let stamp: i64 = headers
            .iter()
            .find(|(key, _)| key == "X-BAPI-TIMESTAMP")
            .unwrap()
            .1
            .parse()
            .unwrap();
        let sign = &headers
            .iter()
            .find(|(key, _)| key == "X-BAPI-SIGN")
            .unwrap()
            .1;
        assert_eq!(sign.len(), 64);
        assert_eq!(*sign, signer.sign_request(stamp, r#"{"category":"spot"}"#));
    }

    #[test]
    fn public_requests_carry_no_key_and_no_signature() {
        let signer = signer();
        for path in PUBLIC_PATHS {
            let parts = RequestParts {
                method: "GET",
                host: "api.bybit.com",
                path,
                query: "category=spot",
                body: "",
            };
            assert!(signer.headers(&parts).unwrap().is_empty());
        }
    }

    #[test]
    fn the_timestamp_follows_the_measured_offset_and_debug_hides_the_key() {
        let signer = signer();
        let before = SystemClock.now_ms();
        signer.set_offset(30_000);
        let stamped = signer.timestamp_ms();
        assert!(stamped >= before + 30_000 && stamped < before + 31_000);
        assert!(format!("{signer:?}").contains("redacted"));
        assert!(!format!("{signer:?}").contains("the-api-key"));
        let (expires, sign) = signer.socket_auth();
        assert!(expires > stamped);
        assert_eq!(sign, signer.sign(&format!("GET/realtime{expires}")));
    }
}
