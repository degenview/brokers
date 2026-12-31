//! Pionex request signing: an HMAC-SHA256, keyed by the API secret, as lower-case hex in the
//! `PIONEX-SIGNATURE` header, with the API key in `PIONEX-KEY`.
//!
//! What is signed is `METHOD` + path + `?` + the query sorted by name (with `timestamp`) + the JSON
//! body, with nothing between them. The query and the body are the bytes that are sent: [`super::api`]
//! puts the query in order and adds the timestamp before it is signed. The market list and the
//! prices are public and carry neither key nor signature.
//!
//! The account stream is signed the same way without a method: the path with its `key` and
//! `timestamp`, followed by the word `websocket_auth` ([`PionexSigner::stream_query`]).

use std::fmt;

use ring::hmac;

use crate::auth::{RequestParts, RequestSigner};
use crate::error::Result;

pub const KEY_HEADER: &str = "PIONEX-KEY";
pub const SIGNATURE_HEADER: &str = "PIONEX-SIGNATURE";

/// The path of the account stream, as it is signed.
const STREAM_PATH: &str = "/ws";

/// Whether a path needs no key.
pub fn is_public(path: &str) -> bool {
    path.starts_with("/api/v1/common/") || path.starts_with("/api/v1/market/")
}

pub struct PionexSigner {
    api_key: String,
    key: hmac::Key,
}

impl fmt::Debug for PionexSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PionexSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl PionexSigner {
    pub fn new(api_key: &str, api_secret: &str) -> Self {
        Self {
            api_key: api_key.trim().to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA256, api_secret.trim().as_bytes()),
        }
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    fn sign(&self, text: &str) -> String {
        let tag = hmac::sign(&self.key, text.as_bytes());
        tag.as_ref().iter().fold(String::new(), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
    }

    /// The signature of a request: `query` is sorted, holds the timestamp and has no leading `?`.
    pub fn sign_request(&self, method: &str, path: &str, query: &str, body: &str) -> String {
        self.sign(&format!("{method}{path}?{query}{body}"))
    }

    /// The query of the account stream's address, and the signature in it.
    pub fn stream_query(&self, timestamp_ms: i64) -> (String, String) {
        let query = format!("key={}&timestamp={timestamp_ms}", self.api_key);
        let signature = self.sign(&format!("{STREAM_PATH}?{query}websocket_auth"));
        (format!("{query}&signature={signature}"), signature)
    }
}

impl RequestSigner for PionexSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        if is_public(request.path) {
            return Ok(Vec::new());
        }
        Ok(vec![
            (KEY_HEADER.to_owned(), self.api_key.clone()),
            (
                SIGNATURE_HEADER.to_owned(),
                self.sign_request(request.method, request.path, request.query, request.body),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The throwaway key and secret printed in Pionex's own documentation.
    const DOC_KEY: &str = "OElNn5D_Frnf5MR0ChjYdG7PunK0AOgHTvevwzWS";
    const DOC_SECRET: &str = "NFqv4MB3hB0SOiEsJNDP9e0jDdKPWbDqS_Z1dbU4";

    /// Pionex's documented example, digest included. It signs a `GET` with a body, which is odd but
    /// is what the digest is of: the body with the space after its colon.
    #[test]
    fn the_documented_rest_example_is_reproduced() {
        let signer = PionexSigner::new(DOC_KEY, DOC_SECRET);
        assert_eq!(
            signer.sign_request(
                "GET",
                "/api/v1/trade/allOrders",
                "limit=1&symbol=BTC_USDT&timestamp=1655896754515",
                r#"{"symbol": "BTC_USDT"}"#,
            ),
            "ec83d21e1237cbe7e0172f79c0e3a4741c86f6b201ba762f21149bf195519be1"
        );
    }

    /// The same request without a body, which is how a `GET` is sent. The digest was computed with
    /// Python's `hmac`, not taken from Pionex.
    #[test]
    fn a_get_signs_its_query_alone() {
        let headers = PionexSigner::new(DOC_KEY, DOC_SECRET)
            .headers(&RequestParts {
                method: "GET",
                host: "api.pionex.com",
                path: "/api/v1/trade/allOrders",
                query: "limit=1&symbol=BTC_USDT&timestamp=1655896754515",
                body: "",
            })
            .unwrap();
        assert_eq!(
            headers,
            [
                (KEY_HEADER.to_owned(), DOC_KEY.to_owned()),
                (
                    SIGNATURE_HEADER.to_owned(),
                    "25dbbd2a6478ec4870653249d644cfb246eee4da347645cc98373f275e189242".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn the_documented_stream_example_is_reproduced() {
        let (query, signature) =
            PionexSigner::new(DOC_KEY, DOC_SECRET).stream_query(1_655_896_754_515);
        assert_eq!(
            signature,
            "3e901247350e744353f4a7a479fd67181184a627b119352ec1b7a432925e772c"
        );
        assert_eq!(
            query,
            format!("key={DOC_KEY}&timestamp=1655896754515&signature={signature}")
        );
    }

    #[test]
    fn public_paths_carry_no_key() {
        let signer = PionexSigner::new(DOC_KEY, DOC_SECRET);
        for path in ["/api/v1/common/symbols", "/api/v1/market/bookTickers"] {
            let parts = RequestParts {
                method: "GET",
                host: "api.pionex.com",
                path,
                query: "",
                body: "",
            };
            assert!(signer.headers(&parts).unwrap().is_empty(), "{path}");
        }
        for path in ["/api/v1/trade/order", "/api/v1/account/balances"] {
            assert!(!is_public(path), "{path}");
        }
    }
}
