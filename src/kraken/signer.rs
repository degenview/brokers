//! Kraken request signing for the Spot REST API.
//!
//! Every private request is a `POST` to `/0/private/…` with a form-encoded body that starts with a
//! `nonce`, and two headers: `API-Key` (the public key) and `API-Sign`, the base64 of
//!
//! ```text
//! HMAC-SHA512( key = base64decode(private key),
//!              message = URI path + SHA256( nonce + body ) )
//! ```
//!
//! `body` is exactly the text sent, nonce included. The signer builds that text, so what is signed
//! and what is sent cannot differ (see `RequestSigner::sign_form`).
//!
//! The nonce must be strictly greater than every nonce Kraken has seen for the key, or the request
//! is refused with `EAPI:Invalid nonce` (and too many of those can ban the key for a while). So a
//! nonce is a millisecond timestamp, corrected by the offset measured against Kraken's clock, that
//! is **never repeated and never goes backwards**: it is at least one more than the last nonce this
//! signer handed out, however many threads ask. Concurrent requests must also *arrive* in the
//! order their nonces were taken: [`super::api::Api`] serialises private requests for that.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::{digest, hmac};

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner, SignedForm};
use crate::error::{BrokerError, ErrorKind, Result};

/// How many recent signatures and nonces are remembered so they can be taken out of error text.
const REMEMBERED: usize = 64;

pub struct KrakenSigner {
    api_key: String,
    key: hmac::Key,
    clock: Arc<dyn Clock>,
    /// Kraken's time minus this computer's, in milliseconds (measured to within a second).
    offset_ms: AtomicI64,
    last_nonce: AtomicU64,
    /// The signatures and nonces of recent requests, newest last. Not secrets of the user's, but a
    /// signed request must not be reconstructable from an error, so they are scrubbed like one.
    recent: Mutex<VecDeque<String>>,
}

impl fmt::Debug for KrakenSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KrakenSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl KrakenSigner {
    /// `private_key` is the base64 text Kraken shows. A key that is not valid base64 is refused
    /// without saying anything about its content.
    pub fn new(api_key: &str, private_key: &str, clock: Arc<dyn Clock>) -> Result<Self> {
        let decoded = STANDARD.decode(private_key.trim()).map_err(|_| {
            BrokerError::new(
                ErrorKind::Invalid,
                "The private key is not valid. Copy the whole private key Kraken showed, including the = signs at its end.",
            )
        })?;
        if decoded.is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "The private key is empty.",
            ));
        }
        Ok(Self {
            api_key: api_key.trim().to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA512, &decoded),
            clock,
            offset_ms: AtomicI64::new(0),
            last_nonce: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::new()),
        })
    }

    /// Records how far this computer's clock is from Kraken's.
    pub fn set_offset(&self, offset_ms: i64) {
        self.offset_ms.store(offset_ms, Ordering::SeqCst);
    }

    /// A moment of this computer's clock on Kraken's, as far as it is known.
    pub fn as_server_ms(&self, local_ms: i64) -> i64 {
        local_ms.saturating_add(self.offset_ms.load(Ordering::SeqCst))
    }

    /// Kraken's clock now, as far as it is known, in milliseconds.
    pub fn server_now_ms(&self) -> i64 {
        self.clock.now_ms() + self.offset_ms.load(Ordering::SeqCst)
    }

    /// The next nonce: the corrected clock in milliseconds, or one more than the last nonce if the
    /// clock has not moved past it (two calls in a millisecond, or a clock stepped backwards).
    pub fn next_nonce(&self) -> u64 {
        // A clock that cannot be read as a positive number of milliseconds never lowers the nonce:
        // the counter alone then supplies it.
        let clock = u64::try_from(self.server_now_ms()).ok();
        let mut last = self.last_nonce.load(Ordering::SeqCst);
        loop {
            let next = last.saturating_add(1);
            let taken = clock.map_or(next, |now| now.max(next));
            match self.last_nonce.compare_exchange_weak(
                last,
                taken,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return taken,
                Err(seen) => last = seen,
            }
        }
    }

    /// The `API-Sign` value for `body` (nonce included) sent to `path`.
    pub fn sign(&self, path: &str, nonce: u64, body: &str) -> String {
        let inner = digest::digest(&digest::SHA256, format!("{nonce}{body}").as_bytes());
        let mut message = Vec::with_capacity(path.len() + inner.as_ref().len());
        message.extend_from_slice(path.as_bytes());
        message.extend_from_slice(inner.as_ref());
        STANDARD.encode(hmac::sign(&self.key, &message).as_ref())
    }

    /// Takes the signatures and nonces of recent requests, and anything shaped like a `nonce=`
    /// parameter, out of `text`.
    pub fn redact(&self, text: &str) -> String {
        let mut out = redact_nonce_parameters(text);
        let recent = self
            .recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for value in recent {
            if out.contains(&value) {
                out = out.replace(&value, "[redacted]");
            }
        }
        out
    }

    fn remember(&self, nonce: u64, signature: &str) {
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        recent.push_back(signature.to_owned());
        recent.push_back(nonce.to_string());
        while recent.len() > REMEMBERED {
            recent.pop_front();
        }
    }
}

/// `nonce=1616492376594` becomes `nonce=[redacted]`, wherever it appears.
fn redact_nonce_parameters(text: &str) -> String {
    const KEY: &str = "nonce=";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(KEY) {
        out.push_str(&rest[..at + KEY.len()]);
        out.push_str("[redacted]");
        rest = &rest[at + KEY.len()..];
        let skip = rest.chars().take_while(char::is_ascii_digit).count();
        rest = &rest[skip..];
    }
    out.push_str(rest);
    out
}

/// Whether `path` needs the key and a signature.
pub fn is_private(path: &str) -> bool {
    path.starts_with("/0/private/")
}

impl RequestSigner for KrakenSigner {
    /// Only private requests are signed, and those are form posts (see [`Self::sign_form`]); the
    /// reads that are `GET`s are public.
    fn headers(&self, _request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    fn sign_form(&self, request: &RequestParts<'_>, form: &str) -> Result<SignedForm> {
        if !is_private(request.path) {
            return Ok(SignedForm {
                headers: Vec::new(),
                body: form.to_owned(),
            });
        }
        let nonce = self.next_nonce();
        let body = if form.is_empty() {
            format!("nonce={nonce}")
        } else {
            format!("nonce={nonce}&{form}")
        };
        let signature = self.sign(request.path, nonce, &body);
        self.remember(nonce, &signature);
        Ok(SignedForm {
            headers: vec![
                ("API-Key".to_owned(), self.api_key.clone()),
                ("API-Sign".to_owned(), signature),
            ],
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SystemClock;
    use crate::testing::ManualClock;

    /// The private key of Kraken's documented signing example (Spot REST authentication guide).
    pub(crate) const DOC_KEY: &str =
        "kQH5HW/8p1uGOVjbgWA7FunAmGO8lsSUXNsu3eow76sz84Q18fWxnyRzBHCd3pd5nE9qa99HAZtuZuj6F1huXg==";

    fn signer() -> KrakenSigner {
        KrakenSigner::new("the-api-key", DOC_KEY, Arc::new(SystemClock)).unwrap()
    }

    /// The nonce of a form body, read from the body as Kraken reads it (the first field).
    fn nonce_of(body: &str) -> u64 {
        body.split('&')
            .next()
            .and_then(|first| first.strip_prefix("nonce="))
            .and_then(|digits| digits.parse().ok())
            .expect("a body starts with its nonce")
    }

    #[test]
    fn the_signature_matches_krakens_documented_example() {
        // From docs.kraken.com, "Authentication": private key, nonce, encoded payload, URI path and
        // the API-Sign that goes with them. The one verified fact in this adapter's wire format.
        let body =
            "nonce=1616492376594&ordertype=limit&pair=XBTUSD&price=37500&type=buy&volume=1.25";
        let signature = signer().sign("/0/private/AddOrder", nonce_of(body), body);
        assert_eq!(
            signature,
            "4/dpxb3iT4tp/ZCVEwSnEsLxx0bqyhLpdfOpc6fn7OR8+UClSV5n9E6aSS8MPtnRfp32bAb0nmbRn6H8ndwLUQ=="
        );
    }

    /// Signatures made by a second, independent implementation (Python's `hmac`, `hashlib` and
    /// `base64`, written from the guide's sentence and checked against the documented example
    /// first), for bodies of the shapes this adapter sends: percent-encoded values, a `/` in a
    /// pair, a UUID, a nonce of 17 digits. The nonce is read from the body, as Kraken reads it.
    #[test]
    fn signatures_agree_with_an_independent_implementation() {
        let cases = [
            (
                "/0/private/Balance",
                "nonce=1797239120123",
                "A3gRvyXSShkVRjV4wKd/SKEK6cK/BuX0JS1dRtEXWaHYruMQNgx+lcIvXkRLTqULwMk+iT2a4cEj/NEQR47NbQ==",
            ),
            (
                "/0/private/OpenOrders",
                "nonce=1797239121000&cl_ord_id=a%2Bb%20c%26d%3De",
                "3PxmTFuXP5OMeegGHunknqnAxi+4mBXZA9p9psNqb7PjUw8j1mi4kN/FrybXAahL3BspTBdxHKqYbjDaqa+iTQ==",
            ),
            (
                "/0/private/AddOrder",
                "nonce=1797239122001&pair=BTC%2FUSD&type=sell&ordertype=limit&price=46858.1&volume=0.00006&cl_ord_id=0f8d3b2a-7c1e-4d6f-9a52-3b1c2d4e5f60&validate=true",
                "1XKhAYAnF9zmqkl0BT4b9EpfqCNvrkZ75XoFYne7a+LDGDkE87VgGcLBcuUoAvBLyqSScp0ijzqxl58BN5d9Yw==",
            ),
            (
                "/0/private/AmendOrder",
                "nonce=1797239123999&txid=OQCLML-BW3P3-BUCMWZ&limit_price=30010.5&order_qty=1.25",
                "a2Xo/5h9WPc8nHcQgVBsaFqIbvFHdlU3ZJHIWkogXrUBSdfQMc9mBANOuRFH3iEBNn2oywXhJToFOCYs27nktw==",
            ),
            (
                "/0/private/GetWebSocketsToken",
                "nonce=18446744073709551",
                "X7n41GVS2Voh/lVkZ/mSPXF9e94uiCWhRq0r3wuHYjiK0leNoVllAuDMpkATd0VBUfZf30VGigfZZmOrnGpfKA==",
            ),
        ];
        let signer = signer();
        for (path, body, expected) in cases {
            assert_eq!(signer.sign(path, nonce_of(body), body), expected, "{path}");
        }
    }

    #[test]
    fn a_form_is_signed_over_exactly_the_body_that_is_sent() {
        let signer = signer();
        let parts = RequestParts {
            method: "POST",
            host: "api.kraken.com",
            path: "/0/private/AddOrder",
            query: "",
            body: "",
        };
        let signed = signer.sign_form(&parts, "pair=XBTUSD&type=buy").unwrap();
        let (nonce_part, rest) = signed.body.split_once('&').unwrap();
        assert_eq!(rest, "pair=XBTUSD&type=buy");
        let nonce: u64 = nonce_part.strip_prefix("nonce=").unwrap().parse().unwrap();
        let sign = signed
            .headers
            .iter()
            .find(|(name, _)| name == "API-Sign")
            .map(|(_, value)| value.clone())
            .unwrap();
        assert_eq!(
            sign,
            signer.sign("/0/private/AddOrder", nonce, &signed.body)
        );
        assert!(
            signed
                .headers
                .contains(&("API-Key".to_owned(), "the-api-key".to_owned()))
        );
        // A request with no parameters of its own is just the nonce.
        let bare = signer.sign_form(&parts, "").unwrap();
        assert!(bare.body.starts_with("nonce=") && !bare.body.contains('&'));
    }

    #[test]
    fn public_requests_carry_neither_key_nor_signature() {
        let parts = RequestParts {
            method: "GET",
            host: "api.kraken.com",
            path: "/0/public/Time",
            query: "",
            body: "",
        };
        assert!(signer().headers(&parts).unwrap().is_empty());
        let signed = signer().sign_form(&parts, "a=1").unwrap();
        assert!(signed.headers.is_empty());
        assert_eq!(signed.body, "a=1");
    }

    #[test]
    fn a_nonce_is_never_repeated_and_never_goes_backwards() {
        let clock = Arc::new(ManualClock::new(0));
        let signer = KrakenSigner::new("k", DOC_KEY, clock.clone()).unwrap();
        let first = signer.next_nonce();
        // Many in the same millisecond.
        let mut last = first;
        for _ in 0..1000 {
            let next = signer.next_nonce();
            assert!(next > last);
            last = next;
        }
        // A clock that jumps back (a manual step, an NTP correction) does not lower it.
        clock.set_ahead(-3_600_000);
        assert!(signer.next_nonce() > last);
        // A measured offset moves it forward with the clock, and only forward.
        let signer = KrakenSigner::new("k", DOC_KEY, Arc::new(SystemClock)).unwrap();
        let before = signer.next_nonce();
        signer.set_offset(60_000);
        assert!(signer.next_nonce() >= before + 59_000);
        signer.set_offset(-60_000);
        assert!(
            signer.next_nonce() > before + 59_000,
            "never goes backwards"
        );
    }

    #[test]
    fn threads_asking_together_never_share_a_nonce() {
        let signer = Arc::new(signer());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let signer = Arc::clone(&signer);
                std::thread::spawn(move || {
                    (0..500).map(|_| signer.next_nonce()).collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all: Vec<u64> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let total = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), total);
    }

    #[test]
    fn a_private_key_that_is_not_base64_is_refused_without_echoing_it() {
        let error = KrakenSigner::new("k", "not base64 !!! secret-text", Arc::new(SystemClock))
            .err()
            .unwrap();
        assert_eq!(error.kind, ErrorKind::Invalid);
        let shown = format!("{error} {} {:?}", error.detail, error.code);
        assert!(!shown.contains("secret-text"));
        assert!(KrakenSigner::new("k", "", Arc::new(SystemClock)).is_err());
    }

    #[test]
    fn recent_signatures_and_nonces_are_taken_out_of_text() {
        let signer = signer();
        let parts = RequestParts {
            method: "POST",
            host: "h",
            path: "/0/private/Balance",
            query: "",
            body: "",
        };
        let signed = signer.sign_form(&parts, "").unwrap();
        let signature = signed.headers[1].1.clone();
        let echoed = format!(
            "sent {} with {signature} and nonce=999 and 12345",
            signed.body
        );
        let clean = signer.redact(&echoed);
        assert!(!clean.contains(&signature), "{clean}");
        assert!(
            !clean.contains("nonce=9") && !clean.contains(&signed.body),
            "{clean}"
        );
        assert!(clean.contains("12345"), "other text is left alone");
        assert!(format!("{signer:?}").contains("redacted"));
        assert!(!format!("{signer:?}").contains("the-api-key"));
    }
}
