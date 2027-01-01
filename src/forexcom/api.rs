//! The signed-in session and CIAPI's errors. A session token is asked for with the username,
//! password and AppKey, sent in headers with every read, and asked for once more when the host
//! says it ran out. A refused sign-in is not repeated: retrying a wrong password locks accounts.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use serde_json::{Value, json};

use super::descriptor::{APP_KEY, ID, PASSWORD};
use super::wire;
use crate::adapter::SharedSessions;
use crate::auth::{RequestParts, RequestSigner};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::model::types::BrokerId;
use crate::secret::Credentials;

pub const SESSION: &str = "/v2/session";
pub const ACCOUNTS: &str = "/v2/UserAccount/ClientAndTradingAccount";
pub const MARGIN: &str = "/TradingAPI/margin/ClientAccountMargin";
pub const POSITIONS: &str = "/TradingAPI/order/openpositions";
pub const ORDERS: &str = "/TradingAPI/order/activestoplimitorders";
pub const ORDER_HISTORY: &str = "/TradingAPI/order/stoplimitorderhistory";
pub const TRADE_HISTORY: &str = "/TradingAPI/order/tradehistory";
pub const LOOKUP: &str = "/TradingAPI/message/lookup";

/// CIAPI's own error codes, sent in the body of a failed answer.
const BAD_CREDENTIALS: i64 = 4010;
const BAD_SESSION: i64 = 4011;
const THROTTLED: i64 = 5002;
const NO_DATA: i64 = 5001;
/// The longest CIAPI text that is repeated in an error.
const ECHO_LIMIT: usize = 200;

/// Puts the session in the headers of every request but the sign-in itself.
pub struct SessionSigner {
    username: String,
    token: RwLock<Option<String>>,
}

impl fmt::Debug for SessionSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSigner")
            .field("credentials", &"<redacted>")
            .finish()
    }
}

/// Whether a value can travel in a header as it is.
fn header_safe(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
}

impl SessionSigner {
    pub fn new(username: &str) -> Result<Self> {
        let username = username.trim();
        if !header_safe(username) {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "The username could not be read. Enter it as FOREX.com has it.",
            ));
        }
        Ok(Self {
            username: username.to_owned(),
            token: RwLock::new(None),
        })
    }

    fn token(&self) -> Option<String> {
        self.token
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, token: Option<String>) {
        *self.token.write().unwrap_or_else(PoisonError::into_inner) = token;
    }
}

impl RequestSigner for SessionSigner {
    fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
        if request.path == SESSION {
            return Ok(Vec::new());
        }
        let Some(token) = self.token() else {
            return Ok(Vec::new());
        };
        Ok(vec![
            ("UserName".to_owned(), self.username.clone()),
            ("Session".to_owned(), token),
        ])
    }
}

/// The session of a connection nothing shares one with.
#[derive(Default)]
pub(super) struct OwnSession(Mutex<Option<String>>);

impl SharedSessions for OwnSession {
    fn token(
        &self,
        _broker: BrokerId,
        _credentials: &Credentials,
        stale: Option<&str>,
        open: &mut dyn FnMut() -> Result<String>,
    ) -> Result<String> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(token) = held.as_ref().filter(|token| Some(token.as_str()) != stale) {
            return Ok(token.clone());
        }
        *held = None;
        let token = open()?;
        *held = Some(token.clone());
        Ok(token)
    }
}

pub struct Api {
    http: HttpClient,
    signer: Arc<SessionSigner>,
    credentials: Credentials,
    sessions: Arc<dyn SharedSessions>,
    /// Held across a sign-in, so reads that find the session gone together send one. Holds the
    /// refusal of a sign-in the host turned down.
    signing_in: Mutex<Option<BrokerError>>,
}

impl Api {
    pub fn new(
        http: HttpClient,
        signer: Arc<SessionSigner>,
        credentials: &Credentials,
        sessions: Option<&Arc<dyn SharedSessions>>,
    ) -> Self {
        Self {
            http,
            signer,
            credentials: credentials.clone(),
            sessions: sessions.map_or_else(|| Arc::new(OwnSession::default()) as _, Arc::clone),
            signing_in: Mutex::new(None),
        }
    }

    /// The session's token, signed in for if none other than `stale` is held.
    pub fn sign_in(&self, stale: Option<&str>) -> Result<String> {
        let mut refused = self
            .signing_in
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(error) = refused.as_ref() {
            return Err(error.clone());
        }
        let answer = self
            .sessions
            .token(ID, &self.credentials, stale, &mut || self.ask_for_session());
        match answer {
            Ok(token) if header_safe(&token) => {
                self.http.scrubber().learn(&token);
                self.signer.set(Some(token.clone()));
                Ok(token)
            }
            Ok(_) => Err(no_session()),
            Err(error) => {
                self.signer.set(None);
                if matches!(error.kind, ErrorKind::Auth | ErrorKind::Permission) {
                    *refused = Some(error.clone());
                }
                Err(error)
            }
        }
    }

    fn ask_for_session(&self) -> Result<String> {
        let body = json!({
            "UserName": self.signer.username,
            "Password": self.credentials.get(PASSWORD).unwrap_or_default(),
            "AppKey": self.credentials.get(APP_KEY).unwrap_or_default().trim(),
            "AppVersion": "1",
            "AppComments": "",
        });
        let answer = self.checked(self.http.post_read(SESSION, &body))?;
        match wire::text(&answer, &["Session"]) {
            Some(token) if header_safe(token) => Ok(token.to_owned()),
            _ => Err(no_session()),
        }
    }

    /// A read, signed in first if need be, and once more if the session ran out. The token is
    /// asked for every time: whoever shares it may have replaced it.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let used = self.sign_in(None)?;
        match self.checked(self.http.get(path, query)) {
            Err(error) if session_ran_out(&error) => {
                self.sign_in(Some(&used))?;
                self.checked(self.http.get(path, query))
            }
            answer => answer,
        }
    }
    /// An answer with CIAPI's own meaning of a failure, which its HTTP status does not always
    /// carry.
    fn checked(&self, answer: Result<Value>) -> Result<Value> {
        match answer {
            Ok(value) => match wire::integer(&value, &["ErrorCode"]).filter(|code| *code != 0) {
                None => Ok(value),
                Some(code) => {
                    // Unlike an error's detail, a successful reply has not been scrubbed.
                    let words = wire::text(&value, &["ErrorMessage"])
                        .map(|words| self.http.scrubber().scrub(words));
                    let mut error = BrokerError::new(ErrorKind::Rejected, "FOREX.com refused it.");
                    error.code = Some(code.to_string());
                    Err(refine(error, words))
                }
            },
            Err(error) => {
                let words = body_of(&error.detail)
                    .and_then(|body| wire::text(&body, &["ErrorMessage"]).map(str::to_owned));
                Err(refine(error, words))
            }
        }
    }
}

/// CIAPI's code in the reply the shared client kept in the error's detail, or the code of a
/// successful reply that carried one.
fn code_of(error: &BrokerError) -> Option<i64> {
    match &error.code {
        Some(code) => code.parse().ok(),
        None => wire::integer(&body_of(&error.detail)?, &["ErrorCode"]),
    }
}

fn body_of(detail: &str) -> Option<Value> {
    serde_json::from_str(&detail[detail.find('{')?..]).ok()
}

/// A sign-in that answered without a session.
fn no_session() -> BrokerError {
    BrokerError::new(
        ErrorKind::Auth,
        "FOREX.com did not open a session. A two-factor sign-in or a password that must be \
         changed cannot be completed here.",
    )
}

fn session_ran_out(error: &BrokerError) -> bool {
    match code_of(error) {
        Some(code) if code != 0 => code == BAD_SESSION,
        _ => error.kind == ErrorKind::Auth,
    }
}

fn refine(mut error: BrokerError, words: Option<String>) -> BrokerError {
    let code = code_of(&error);
    if let Some(code) = code {
        error.code = Some(code.to_string());
    }
    match code {
        Some(BAD_CREDENTIALS) => {
            error.kind = ErrorKind::Auth;
            error.user_text = "FOREX.com refused the username, password or AppKey.".to_owned();
        }
        Some(BAD_SESSION) => {
            error.kind = ErrorKind::Auth;
            error.user_text = "The FOREX.com session ran out.".to_owned();
        }
        Some(THROTTLED) => {
            error.kind = ErrorKind::RateLimited {
                retry_after_ms: None,
            };
            error.user_text = "FOREX.com asked to slow down.".to_owned();
        }
        // A list with nothing to say is not a fault of the request: a history that answers this
        // must not hold back the positions.
        Some(NO_DATA) => {
            error.kind = ErrorKind::NotFound;
            error.user_text = "FOREX.com has no data for that.".to_owned();
        }
        _ => {
            if let (ErrorKind::Rejected, Some(words)) = (error.kind, words) {
                let words: String = words.chars().take(ECHO_LIMIT).collect();
                error.user_text = format!("FOREX.com refused it: {words}");
            }
        }
    }
    error
}
