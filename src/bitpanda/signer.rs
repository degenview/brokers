//! Fusion authentication: the API key in an `x-api-key` header. Nothing is signed.

use std::fmt;

use crate::auth::{RequestParts, RequestSigner};
use crate::error::{BrokerError, ErrorKind, Result};

pub const HEADER_KEY: &str = "x-api-key";

pub struct ApiKeySigner {
    key: String,
}

impl fmt::Debug for ApiKeySigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiKeySigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl ApiKeySigner {
    /// A key that could not be sent in a header is refused here, so it is never echoed by the
    /// HTTP library's own error.
    pub fn new(key: &str) -> Result<Self> {
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "The API key could not be read. Paste it as Bitpanda showed it.",
            ));
        }
        Ok(Self {
            key: key.to_owned(),
        })
    }
}

impl RequestSigner for ApiKeySigner {
    fn headers(&self, _request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        Ok(vec![(HEADER_KEY.to_owned(), self.key.clone())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_with_spaces_or_control_characters_is_refused_without_quoting_it() {
        for bad in ["", "  ", "abc def", "abc\r\nx: y", "kéy"] {
            let error = ApiKeySigner::new(bad).unwrap_err();
            assert!(!error.user_text.contains("abc"), "{bad:?}");
        }
        assert!(ApiKeySigner::new(" abc123 ").is_ok());
    }
}
