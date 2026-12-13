//! Request signing. Each broker authenticates differently (a signed token, an HMAC over the
//! query, an HMAC with a nonce); an adapter owns the signer it needs and the rest of the crate
//! only sees [`RequestSigner`]. Signers specific to one broker live in that broker's module.

use crate::error::Result;

pub mod der;

/// The parts of a request a signature may cover.
#[derive(Clone, Copy, Debug)]
pub struct RequestParts<'a> {
    pub method: &'a str,
    pub host: &'a str,
    /// The path without a query string.
    pub path: &'a str,
    /// The query string as it will be sent (percent-encoded, no leading `?`); empty when there is
    /// none. A signer that signs the query reads it here.
    pub query: &'a str,
}

/// Produces the headers that authenticate one request. Called once per request: tokens expire in
/// minutes and are never reused.
pub trait RequestSigner: Send + Sync {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>>;

    /// Extra query parameters, already encoded (`a=1&b=2`), appended after the request's own query
    /// when it is sent. A broker that signs the query puts its timestamp and signature here. The
    /// default adds nothing.
    fn query_suffix(&self, _request: &RequestParts<'_>) -> Result<String> {
        Ok(String::new())
    }
}
