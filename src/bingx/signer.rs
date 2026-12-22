//! BingX request signing: an HMAC-SHA256 of the request's parameters, keyed by the secret key, as
//! lower-case hex in a `signature` parameter, with the API key in the `X-BX-APIKEY` header.
//!
//! The parameters are every one the request carries (the query, or the form body of a `POST`)
//! including `timestamp`, **sorted by name** (ASCII order) and joined as `name=value&name=value`,
//! with the values **as they are, not percent-encoded**. `signature` is not part of what is signed
//! and is sent last. The text is made by [`canonical`]: the query this crate sends is already in
//! that order, and this reads it back decoded, so the signed text and the sent text cannot differ.
//!
//! Three kinds of path (BingX's own documentation and the live service, read 2026-12-22):
//!
//! * public market data: no key, no signature, no timestamp;
//! * the listen-key endpoints of the account stream: the key header only (the documentation
//!   shows no timestamp or signature for them);
//! * everything else: the key, a `timestamp` in milliseconds and a `signature`.
//!
//! The timestamp is made by the caller (`api.rs`) from this computer's clock corrected
//! by the offset measured against BingX's server time when connecting, and placed in the
//! parameters before they are signed here.

use std::fmt;

use ring::hmac;

use crate::auth::{RequestParts, RequestSigner, SignedForm};
use crate::error::{BrokerError, Result};

/// The header that carries the API key.
pub const KEY_HEADER: &str = "X-BX-APIKEY";

/// Paths that need no key and no signature.
const PUBLIC_PATHS: [&str; 5] = [
    "/openApi/spot/v1/common/symbols",
    "/openApi/spot/v1/ticker/24hr",
    "/openApi/spot/v1/ticker/bookTicker",
    "/openApi/spot/v2/ticker/price",
    "/openApi/swap/v2/server/time",
];

/// The listen-key endpoints: the key header, and nothing to sign.
pub const LISTEN_KEY_PATH: &str = "/openApi/user/auth/userDataStream";

pub fn is_public(path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
}

fn is_key_only(path: &str) -> bool {
    path == LISTEN_KEY_PATH
}

pub struct BingxSigner {
    api_key: String,
    key: hmac::Key,
}

impl fmt::Debug for BingxSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BingxSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl BingxSigner {
    pub fn new(api_key: &str, secret_key: &str) -> Self {
        Self {
            api_key: api_key.trim().to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA256, secret_key.trim().as_bytes()),
        }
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

    fn key_header(&self) -> Vec<(String, String)> {
        vec![(KEY_HEADER.to_owned(), self.api_key.clone())]
    }
}

/// Characters BingX's own client refuses in a parameter value: they would change what the text
/// means once it is split on `&` and `=`.
fn forbidden(value: &str) -> bool {
    value
        .chars()
        .any(|c| matches!(c, '&' | '=' | '?' | '#' | '\r' | '\n'))
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .filter(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The text that is signed for a query or form (`a=1&b=2`, percent-encoded): its parameters
/// decoded, sorted by name and joined again. A value that holds a character that would change the
/// meaning of the text is refused: nothing is signed or sent.
pub fn canonical(encoded: &str) -> Result<String> {
    let mut pairs: Vec<(String, String)> = encoded
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name), decode(value))
        })
        .collect();
    if pairs
        .iter()
        .any(|(name, value)| forbidden(value) || forbidden(name))
    {
        return Err(BrokerError::invalid(
            "A value of this request holds a character BingX cannot sign. Nothing was sent.",
        ));
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&"))
}

impl RequestSigner for BingxSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        if is_public(request.path) {
            return Ok(Vec::new());
        }
        Ok(self.key_header())
    }

    fn query_suffix(&self, request: &RequestParts<'_>) -> Result<String> {
        // A `POST` carries its parameters, and so its signature, in the form body (`sign_form`).
        if is_public(request.path)
            || is_key_only(request.path)
            || request.method.eq_ignore_ascii_case("POST")
        {
            return Ok(String::new());
        }
        Ok(format!(
            "signature={}",
            self.sign(&canonical(request.query)?)
        ))
    }

    fn sign_form(&self, request: &RequestParts<'_>, form: &str) -> Result<SignedForm> {
        let headers = self.headers(request)?;
        if is_public(request.path) || is_key_only(request.path) {
            return Ok(SignedForm {
                headers,
                body: form.to_owned(),
            });
        }
        let signature = self.sign(&canonical(form)?);
        let body = if form.is_empty() {
            format!("signature={signature}")
        } else {
            format!("{form}&signature={signature}")
        };
        Ok(SignedForm { headers, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer() -> BingxSigner {
        BingxSigner::new("the-api-key", "the-secret")
    }

    fn parts<'a>(method: &'a str, path: &'a str, query: &'a str) -> RequestParts<'a> {
        RequestParts {
            method,
            host: "open-api.bingx.com",
            path,
            query,
            body: "",
        }
    }

    // BingX publishes the recipe (sorted parameters, HMAC-SHA256, lower-case hex) and no finished
    // signature. These vectors were computed independently with `openssl dgst -sha256 -hmac` over
    // the exact text the recipe describes.
    #[test]
    fn signatures_follow_the_published_recipe() {
        assert_eq!(
            signer().sign(
                "quantity=0.001&side=BUY&symbol=BTC-USDT&timestamp=1658384314791&type=MARKET"
            ),
            "1ab2703b40af7419b63c268e23790a5139c4fbb9691a5a04cb1b42447e9057be"
        );
        assert_eq!(
            signer().sign("symbol=BTC-USDT&timestamp=1658384314791"),
            "55c8da849f85cc782c42c4a9f4faa719e5d6f92d79b1a96fcd112259f23da138"
        );
    }

    #[test]
    fn the_signed_text_is_the_parameters_sorted_and_decoded() {
        assert_eq!(
            canonical("symbol=BTC-USDT&side=BUY&timestamp=5&price=1.50").unwrap(),
            "price=1.50&side=BUY&symbol=BTC-USDT&timestamp=5"
        );
        // A percent-encoded value is signed as the characters it stands for.
        assert_eq!(canonical("a=%7Bx%7D&A=1").unwrap(), "A=1&a={x}");
        assert_eq!(canonical("").unwrap(), "");
    }

    #[test]
    fn a_value_that_would_change_the_text_is_refused() {
        for bad in ["a=1%26b", "a=1%3Db", "a=%0A", "a=%23", "a=%3F"] {
            assert!(canonical(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_get_is_signed_over_its_query_and_a_post_over_its_form() {
        let signer = signer();
        let get = parts(
            "GET",
            "/openApi/spot/v1/trade/query",
            "orderId=7&symbol=BTC-USDT&timestamp=100",
        );
        assert_eq!(
            signer.headers(&get).unwrap(),
            vec![("X-BX-APIKEY".to_owned(), "the-api-key".to_owned())]
        );
        assert_eq!(
            signer.query_suffix(&get).unwrap(),
            format!(
                "signature={}",
                signer.sign("orderId=7&symbol=BTC-USDT&timestamp=100")
            )
        );
        let post = parts("POST", "/openApi/spot/v1/trade/order", "");
        assert_eq!(
            signer.query_suffix(&post).unwrap(),
            "",
            "the signature is in the body"
        );
        let form = "side=BUY&symbol=BTC-USDT&timestamp=100";
        let signed = signer.sign_form(&post, form).unwrap();
        assert_eq!(
            signed.body,
            format!("{form}&signature={}", signer.sign(form))
        );
        assert_eq!(signed.headers.len(), 1);
    }

    #[test]
    fn public_requests_carry_no_key_and_no_signature() {
        let signer = signer();
        for path in PUBLIC_PATHS {
            let request = parts("GET", path, "symbol=BTC-USDT");
            assert!(signer.headers(&request).unwrap().is_empty());
            assert_eq!(signer.query_suffix(&request).unwrap(), "");
        }
    }

    #[test]
    fn the_listen_key_endpoints_carry_the_key_alone() {
        let signer = signer();
        for method in ["POST", "PUT", "DELETE"] {
            let request = parts(method, LISTEN_KEY_PATH, "listenKey=abc");
            assert_eq!(signer.headers(&request).unwrap().len(), 1);
            assert_eq!(signer.query_suffix(&request).unwrap(), "");
        }
    }

    #[test]
    fn debug_hides_the_key() {
        assert!(format!("{:?}", signer()).contains("redacted"));
        assert!(!format!("{:?}", signer()).contains("the-api-key"));
    }
}
