//! tastytrade authenticates with OAuth 2.0. The user makes their own OAuth app, gives it a grant,
//! and hands DegenView the app's **client secret** and the grant's **refresh token**. Those two buy
//! an **access token** (`POST /oauth/token`), valid for 15 minutes, which every other request
//! carries as `Authorization: Bearer ...`. The refresh token is not rotated.
//!
//! tastytrade blocks an address for hours after repeated failed sign-ins, so a refused token
//! request is remembered and not repeated for [`REFUSAL_PAUSE_MS`]. A new connection (the user
//! saving the fields again) starts over.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine;
use serde_json::{Value, json};

use crate::adapter::Clock;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

pub const TOKEN_PATH: &str = "/oauth/token";
/// How long a refused token request is not repeated.
pub const REFUSAL_PAUSE_MS: i64 = 15 * 60 * 1000;
/// A token is replaced this long before it ends.
const MARGIN_MS: i64 = 60 * 1000;
/// The lifetime tastytrade documents, used when a reply does not say.
const DEFAULT_LIFETIME_S: i64 = 900;

/// The token request itself carries no authorization.
pub(super) struct Unsigned;

impl RequestSigner for Unsigned {
    fn headers(&self, _request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
}

/// The version of the order API this adapter is written for.
pub(super) const ORDER_API_VERSION: &str = "20261012";

#[derive(Default)]
struct State {
    /// The access token and when it stops being used.
    token: Option<(String, i64)>,
    /// A refusal, and until when it is answered without asking again.
    refused: Option<(BrokerError, i64)>,
}

/// Holds the two secrets and the current access token, which lives in memory only.
pub struct TastytradeSigner {
    /// The client for [`TOKEN_PATH`].
    http: HttpClient,
    client_secret: String,
    refresh_token: String,
    clock: Arc<dyn Clock>,
    label: &'static str,
    /// Whether order requests carry [`ORDER_API_VERSION`].
    versioned: bool,
    state: Mutex<State>,
}

impl fmt::Debug for TastytradeSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TastytradeSigner")
            .field("grant", &"<redacted>")
            .finish()
    }
}

impl TastytradeSigner {
    pub(super) fn new(
        http: HttpClient,
        client_secret: &str,
        refresh_token: &str,
        clock: Arc<dyn Clock>,
        label: &'static str,
        versioned: bool,
    ) -> Self {
        Self {
            http,
            client_secret: client_secret.trim().to_owned(),
            refresh_token: refresh_token.trim().to_owned(),
            clock,
            label,
            versioned,
            state: Mutex::default(),
        }
    }

    /// Forgets the access token, after tastytrade refused it.
    pub(super) fn invalidate(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .token = None;
    }

    /// The access token in use, asking for a new one when it is gone or about to end.
    pub(super) fn token(&self) -> Result<String> {
        // Held across the request: two threads must not both ask.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now_ms();
        if let Some((token, until)) = &state.token
            && now < *until
        {
            return Ok(token.clone());
        }
        if let Some((error, until)) = &state.refused
            && now < *until
        {
            return Err(error.clone());
        }
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": self.refresh_token,
            "client_secret": self.client_secret,
        });
        let answer = match self.http.post_read(TOKEN_PATH, &body) {
            Ok(answer) => answer,
            Err(error) => {
                let error = self.explain(error);
                if error.kind == ErrorKind::Auth {
                    state.refused = Some((error.clone(), now.saturating_add(REFUSAL_PAUSE_MS)));
                }
                return Err(error);
            }
        };
        let token = answer
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                BrokerError::new(
                    ErrorKind::Invalid,
                    format!(
                        "{} sent a sign-in reply that could not be read.",
                        self.label
                    ),
                )
            })?
            .to_owned();
        // It must never reach an error text, however a server echoes it.
        self.http.scrubber().learn(&token);
        let lifetime = answer
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .unwrap_or(DEFAULT_LIFETIME_S);
        let until = now.saturating_add((lifetime.saturating_mul(1000) - MARGIN_MS).max(0));
        state.token = Some((token.clone(), until));
        state.refused = None;
        Ok(token)
    }

    /// Why a token request failed. A refusal of the two secrets is an authentication error.
    fn explain(&self, error: BrokerError) -> BrokerError {
        match error.kind {
            ErrorKind::Auth | ErrorKind::Permission | ErrorKind::Rejected => {
                BrokerError::new(ErrorKind::Auth, refused(self.label)).with_detail(error.detail)
            }
            _ => error,
        }
    }

    /// What the access token says it may do, when it says (a `scope` claim in the token): `None`
    /// when it cannot be told. Inferred: tastytrade documents the token as a JWT and does not
    /// document its claims.
    pub(super) fn may_trade(&self) -> Option<bool> {
        scope_allows_trading(&self.token().ok()?)
    }
}

/// What a refused sign-in says.
pub(super) fn refused(label: &str) -> String {
    format!(
        "{label} did not accept this sign-in. Check that the client secret and the refresh token were copied whole, belong to the same OAuth app and to this environment (live and sandbox are separate), and that the grant has not been removed."
    )
}

/// Reads the `scope` claim of a JWT without verifying it: it only decides whether the interface
/// offers trading, never whether the broker allows it.
fn scope_allows_trading(token: &str) -> Option<bool> {
    let claims = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    let scopes: Vec<&str> = match claims.get("scope")? {
        Value::String(text) => text.split_whitespace().collect(),
        Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
        _ => return None,
    };
    (!scopes.is_empty()).then(|| scopes.contains(&"trade"))
}

impl RequestSigner for TastytradeSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        let mut headers = vec![(
            "Authorization".to_owned(),
            format!("Bearer {}", self.token()?),
        )];
        // Without a version the order endpoints answer as their oldest one, which tastytrade will
        // remove.
        if self.versioned && request.path.contains("/orders") {
            headers.push(("Accept-Version".to_owned(), ORDER_API_VERSION.to_owned()));
        }
        Ok(headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(claims: &str) -> String {
        format!(
            "eyJhbGciOiJFUzI1NiJ9.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims)
        )
    }

    #[test]
    fn a_token_says_whether_it_may_trade_only_when_it_names_its_scopes() {
        assert_eq!(
            scope_allows_trading(&jwt(r#"{"scope":"read trade openid"}"#)),
            Some(true)
        );
        assert_eq!(
            scope_allows_trading(&jwt(r#"{"scope":["read","openid"]}"#)),
            Some(false)
        );
        for silent in [jwt("{}"), jwt(r#"{"scope":""}"#), "opaque".to_owned()] {
            assert_eq!(scope_allows_trading(&silent), None, "{silent}");
        }
    }
}
