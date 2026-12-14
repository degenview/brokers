//! Binance request signing: an HMAC-SHA256 of the query string, keyed by the secret key, sent
//! as the last query parameter. The API key travels in the `X-MBX-APIKEY` header.
//!
//! A signed request carries `recvWindow` and `timestamp`. The timestamp is this computer's clock
//! corrected by the offset measured against Binance's `/api/v3/time` when connecting, so a clock
//! that is a few seconds off does not make every order fail.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ring::hmac;

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::Result;

/// How long Binance may take to receive a request before refusing it (its default, and the
/// maximum it recommends).
pub const RECV_WINDOW_MS: u64 = 5000;

/// Paths that need no key and no signature.
const PUBLIC_PATHS: [&str; 3] = [
    "/api/v3/time",
    "/api/v3/exchangeInfo",
    "/api/v3/ticker/bookTicker",
];

pub fn is_public(path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
}

pub struct BinanceSigner {
    api_key: String,
    key: hmac::Key,
    clock: Arc<dyn Clock>,
    /// Binance's time minus this computer's, in milliseconds.
    offset_ms: AtomicI64,
}

impl fmt::Debug for BinanceSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinanceSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl BinanceSigner {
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

    /// Records how far this computer's clock is from Binance's.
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
}

impl RequestSigner for BinanceSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        if is_public(request.path) {
            return Ok(Vec::new());
        }
        Ok(vec![("X-MBX-APIKEY".to_owned(), self.api_key.clone())])
    }

    fn query_suffix(&self, request: &RequestParts<'_>) -> Result<String> {
        if is_public(request.path) {
            return Ok(String::new());
        }
        let own = format!(
            "recvWindow={RECV_WINDOW_MS}&timestamp={}",
            self.timestamp_ms()
        );
        let payload = if request.query.is_empty() {
            own.clone()
        } else {
            format!("{}&{own}", request.query)
        };
        Ok(format!("{own}&signature={}", self.sign(&payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SystemClock;

    const SECRET: &str = "NhqPtmdSJYdKjVHjA7PZj4Mge3R5YNiP1e3UZjInClVN65XAbvqqM6A7H5fATj0j";

    fn signer() -> BinanceSigner {
        BinanceSigner::new("the-api-key", SECRET, Arc::new(SystemClock))
    }

    #[test]
    fn signatures_match_the_examples_in_binances_documentation() {
        // From the REST "SIGNED Endpoint Examples" (HMAC keys).
        assert_eq!(
            signer().sign("symbol=LTCBTC&side=BUY&type=LIMIT&timeInForce=GTC&quantity=1&price=0.1&recvWindow=5000&timestamp=1499827319559"),
            "c8db56825ae71d6d79447849e617115f4a920fa2acdcab2b053c4b2838bd6b71"
        );
        // The same with a non-ASCII symbol, percent-encoded before signing.
        assert_eq!(
            signer().sign("symbol=%EF%BC%91%EF%BC%92%EF%BC%93%EF%BC%94%EF%BC%95%EF%BC%96&side=BUY&type=LIMIT&timeInForce=GTC&quantity=1&price=0.1&recvWindow=5000&timestamp=1499827319559"),
            "e1353ec6b14d888f1164ae9af8228a3dbd508bc82eb867db8ab6046442f33ef3"
        );
        // From the WebSocket API's signing example (parameters sorted by name).
        assert_eq!(
            signer().sign("apiKey=vmPUZE6mv9SD5VNHk4HlWFsOr6aKE2zvsw0MuIgwCIPy6utIco14y7Ju91duEh8A&price=52000.00&quantity=0.01000000&recvWindow=100&side=SELL&symbol=BTCUSDT&timeInForce=GTC&timestamp=1645423376532&type=LIMIT"),
            "aa1b5712c094bc4e57c05a1a5c1fd8d88dcd628338ea863fec7b88e59fe2db24"
        );
    }

    #[test]
    fn the_signature_covers_the_query_and_comes_last() {
        let signer = signer();
        let parts = RequestParts {
            method: "POST",
            host: "api.binance.com",
            path: "/api/v3/order",
            query: "symbol=BTCUSDT&side=BUY",
            body: "",
        };
        let suffix = signer.query_suffix(&parts).unwrap();
        let (unsigned, signature) = suffix.split_once("&signature=").unwrap();
        assert!(unsigned.starts_with("recvWindow=5000&timestamp="));
        assert_eq!(
            signature,
            signer.sign(&format!("symbol=BTCUSDT&side=BUY&{unsigned}"))
        );
        assert_eq!(signature.len(), 64);
        // Without a query of its own the payload is just the suffix's parameters.
        let bare = RequestParts { query: "", ..parts };
        let suffix = signer.query_suffix(&bare).unwrap();
        let (unsigned, signature) = suffix.split_once("&signature=").unwrap();
        assert_eq!(signature, signer.sign(unsigned));
    }

    #[test]
    fn public_requests_carry_neither_key_nor_signature() {
        let signer = signer();
        for path in PUBLIC_PATHS {
            let parts = RequestParts {
                method: "GET",
                host: "api.binance.com",
                path,
                query: "symbol=BTCUSDT",
                body: "",
            };
            assert!(signer.headers(&parts).unwrap().is_empty());
            assert!(signer.query_suffix(&parts).unwrap().is_empty());
        }
        let private = RequestParts {
            method: "GET",
            host: "api.binance.com",
            path: "/api/v3/account",
            query: "",
            body: "",
        };
        assert_eq!(
            signer.headers(&private).unwrap(),
            vec![("X-MBX-APIKEY".to_owned(), "the-api-key".to_owned())]
        );
    }

    #[test]
    fn the_timestamp_follows_the_measured_offset() {
        let signer = signer();
        let before = SystemClock.now_ms();
        signer.set_offset(30_000);
        let stamped = signer.timestamp_ms();
        assert!(stamped >= before + 30_000 && stamped < before + 31_000);
        assert!(format!("{signer:?}").contains("redacted"));
        assert!(!format!("{signer:?}").contains("the-api-key"));
    }
}
