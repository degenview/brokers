//! Robinhood request signing.
//!
//! Every request carries `x-api-key`, `x-timestamp` (Unix seconds, good for 30 seconds) and
//! `x-signature`, the base64 Ed25519 signature of
//!
//! ```text
//! api_key + timestamp + path with its query + METHOD + body
//! ```
//!
//! The body is the exact JSON text sent, left out when there is none. The private key is the
//! base64 of the 32-byte seed, as Robinhood's own script prints it (a 64-byte seed-then-public-key
//! form is read too).

use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::Ed25519KeyPair;

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::{BrokerError, ErrorKind, Result};

pub const HEADER_KEY: &str = "x-api-key";
pub const HEADER_SIGNATURE: &str = "x-signature";
pub const HEADER_TIMESTAMP: &str = "x-timestamp";

/// The bytes of an Ed25519 seed.
const SEED_LEN: usize = 32;

pub struct RobinhoodSigner {
    api_key: String,
    key: Ed25519KeyPair,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for RobinhoodSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RobinhoodSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

fn bad_key() -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        "The private key could not be read. Paste the base64 private key of the pair whose public key you gave Robinhood.",
    )
}

/// The text that is signed: also what the fake exchange checks a request against.
pub fn message(
    api_key: &str,
    timestamp: &str,
    path: &str,
    query: &str,
    method: &str,
    body: &str,
) -> String {
    let question = if query.is_empty() { "" } else { "?" };
    format!("{api_key}{timestamp}{path}{question}{query}{method}{body}")
}

impl RobinhoodSigner {
    pub fn new(api_key: &str, private_key: &str, clock: Arc<dyn Clock>) -> Result<Self> {
        let text: String = private_key.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = STANDARD.decode(text).map_err(|_| bad_key())?;
        let seed = match bytes.len() {
            SEED_LEN => &bytes[..],
            len if len == SEED_LEN * 2 => &bytes[..SEED_LEN],
            _ => return Err(bad_key()),
        };
        let key = Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| bad_key())?;
        Ok(Self {
            api_key: api_key.trim().to_owned(),
            key,
            clock,
        })
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }
}

impl RequestSigner for RobinhoodSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        let timestamp = (self.clock.now_ms() / 1000).to_string();
        let text = message(
            &self.api_key,
            &timestamp,
            request.path,
            request.query,
            request.method,
            request.body,
        );
        let signature = STANDARD.encode(self.key.sign(text.as_bytes()).as_ref());
        Ok(vec![
            (HEADER_KEY.to_owned(), self.api_key.clone()),
            (HEADER_SIGNATURE.to_owned(), signature),
            (HEADER_TIMESTAMP.to_owned(), timestamp),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example of Robinhood's documentation ("Example Signature").
    const PRIVATE: &str = "xQnTJVeQLmw1/Mg2YimEViSpw/SdJcgNXZ5kQkAXNPU=";
    const API_KEY: &str = "rh-api-6148effc-c0b1-486c-8940-a1d099456be6";
    const BODY: &str = r#"{"client_order_id":"131de903-5a9c-4260-abc1-28d562a5dcf0","side":"buy","type":"market","symbol":"BTC-USD","market_order_config":{"asset_quantity":"0.1"}}"#;
    const SIGNATURE: &str =
        "q/nEtxp/P2Or3hph3KejBqnw5o9qeuQ+hYRnB56FaHbjDsNUY9KhB1asMxohDnzdVFSD7StaTqjSd9U9HvaRAw==";

    struct At(i64);

    impl Clock for At {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    #[test]
    fn the_published_example_is_signed_as_published() {
        // The documentation's example body is written as its Python script writes it (a `dict`
        // printed into the message), so it is signed here as that text.
        let body = "{'client_order_id': '131de903-5a9c-4260-abc1-28d562a5dcf0', 'side': 'buy', 'symbol': 'BTC-USD', 'type': 'market', 'market_order_config': {'asset_quantity': '0.1'}}";
        let signer =
            RobinhoodSigner::new(API_KEY, PRIVATE, Arc::new(At(1_698_708_981_000))).expect("a key");
        let headers = signer
            .headers(&RequestParts {
                method: "POST",
                host: "trading.robinhood.com",
                path: "/api/v1/crypto/trading/orders/",
                query: "",
                body,
            })
            .expect("headers");
        assert_eq!(headers[0], (HEADER_KEY.to_owned(), API_KEY.to_owned()));
        assert_eq!(headers[1].1, SIGNATURE);
        assert_eq!(headers[2].1, "1698708981");
        assert!(BODY.contains("131de903"));
    }

    #[test]
    fn the_query_is_signed_as_part_of_the_path() {
        assert_eq!(
            message("k", "5", "/a/", "s=BTC-USD", "GET", ""),
            "k5/a/?s=BTC-USDGET"
        );
    }

    #[test]
    fn only_a_seed_is_a_key() {
        let clock = Arc::new(At(0));
        for bad in ["", "not base64!", "c2hvcnQ="] {
            assert!(
                RobinhoodSigner::new("k", bad, clock.clone()).is_err(),
                "{bad:?}"
            );
        }
        let long = STANDARD.encode([7u8; 64]);
        assert!(RobinhoodSigner::new("k", &long, clock).is_ok());
    }
}
