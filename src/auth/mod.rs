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
    /// The JSON body as it will be sent; empty when the request has none or carries its parameters
    /// in the query or as a form. A signer that signs the body reads it here.
    pub body: &'a str,
}

/// A form-encoded body together with the headers that authenticate it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignedForm {
    pub headers: Vec<(String, String)>,
    /// The exact bytes to send as `application/x-www-form-urlencoded`. A signer that signs the body
    /// signs this text, and the client sends this text, so the two cannot differ.
    pub body: String,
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

    /// The body and headers of a request whose parameters travel form-encoded in the body (`form`
    /// is `a=1&b=2`, percent-encoded, possibly empty). A broker that puts a nonce in the body and
    /// signs the body returns its own text here. The default sends `form` as it is with the
    /// headers of [`RequestSigner::headers`].
    fn sign_form(&self, request: &RequestParts<'_>, form: &str) -> Result<SignedForm> {
        Ok(SignedForm {
            headers: self.headers(request)?,
            body: form.to_owned(),
        })
    }
}
