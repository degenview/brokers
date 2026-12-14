//! Alpaca authenticates every request with two headers, `APCA-API-KEY-ID` and
//! `APCA-API-SECRET-KEY`. Nothing is signed: the secret itself is sent, over TLS, on each request,
//! so it is the one value that must never reach an error, a log or a snapshot (the scrubber is
//! built from both values, see `connection.rs`).

use std::fmt;

use crate::auth::{RequestParts, RequestSigner};
use crate::error::Result;

pub const HEADER_KEY_ID: &str = "APCA-API-KEY-ID";
pub const HEADER_SECRET: &str = "APCA-API-SECRET-KEY";

pub struct AlpacaSigner {
    key_id: String,
    secret: String,
}

impl fmt::Debug for AlpacaSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlpacaSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl AlpacaSigner {
    pub fn new(key_id: &str, secret: &str) -> Self {
        Self {
            key_id: key_id.trim().to_owned(),
            secret: secret.trim().to_owned(),
        }
    }

    /// The credential as the stream's first message carries it.
    pub(super) fn parts(&self) -> (&str, &str) {
        (&self.key_id, &self.secret)
    }
}

impl RequestSigner for AlpacaSigner {
    fn headers(&self, _request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        Ok(vec![
            (HEADER_KEY_ID.to_owned(), self.key_id.clone()),
            (HEADER_SECRET.to_owned(), self.secret.clone()),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_headers_are_sent_trimmed_and_nothing_else() {
        let signer = AlpacaSigner::new("  PKTESTKEYID000000  ", "secret-value-1234\n");
        let parts = RequestParts {
            method: "GET",
            host: "api.alpaca.markets",
            path: "/v2/account",
            query: "",
            body: "",
        };
        assert_eq!(
            signer.headers(&parts).unwrap(),
            vec![
                ("APCA-API-KEY-ID".to_owned(), "PKTESTKEYID000000".to_owned()),
                (
                    "APCA-API-SECRET-KEY".to_owned(),
                    "secret-value-1234".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn debug_shows_neither_value() {
        let shown = format!(
            "{:?}",
            AlpacaSigner::new("PKTESTKEYID000000", "secret-value-1234")
        );
        assert!(!shown.contains("PKTEST") && !shown.contains("secret-value"));
    }
}
