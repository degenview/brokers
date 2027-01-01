//! tastytrade's REST errors.
//!
//! A success is `{"data": ..., "context": ...}` (lists in `data.items`, with `pagination` beside
//! `data`); an error is an HTTP status with `{"error": {"code", "message", "errors": [...]}}`. The
//! shared HTTP client has already read the words and the code and turned the status into a kind;
//! this module puts tastytrade's own words into the sentence.
//!
//! Rules for a request that changes state:
//!
//! * A 400, 403 or 422 is decided before an order exists and is reported as a refusal.
//! * A 404 on a change or cancel says "no such order" only when tastytrade's own error envelope
//!   came with it. A bare 404 (a gateway), a 5xx or an unreadable reply leaves the outcome
//!   unknown: the request may have been carried out.

use std::sync::Arc;

use serde_json::Value;

use super::signer::{self, TastytradeSigner};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;

/// The longest string of tastytrade's that is repeated in an error.
const ECHO_LIMIT: usize = 200;

/// What a request is for, which decides what its failures mean.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    /// Changes nothing (a read, or a dry run).
    Read,
    Place,
    Change,
    Cancel,
}

impl Op {
    fn writes(self) -> bool {
        self != Self::Read
    }
}

pub struct Api {
    http: HttpClient,
    signer: Arc<TastytradeSigner>,
    /// The environment's name for a person.
    label: &'static str,
}

impl Api {
    pub(super) fn new(
        http: HttpClient,
        signer: Arc<TastytradeSigner>,
        label: &'static str,
    ) -> Self {
        Self {
            http,
            signer,
            label,
        }
    }

    /// The `data` of a read. Repeated on a transient failure, and once with a new access token
    /// when the old one is refused.
    pub fn read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.full_read(path, query).map(data_of)
    }

    /// As [`Api::read`], with the whole reply (for `pagination`).
    pub fn full_read(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.with_fresh_token(|| self.http.get(path, query))
    }

    /// The `data` of a `POST` that changes nothing (a dry run).
    pub fn dry_run(&self, path: &str, body: &Value) -> Result<Value> {
        self.with_fresh_token(|| self.http.post_read(path, body))
            .map(data_of)
    }

    fn with_fresh_token(&self, send: impl Fn() -> Result<Value>) -> Result<Value> {
        match send() {
            Err(error) if error.kind == ErrorKind::Auth => {
                self.signer.invalidate();
                send().map_err(|error| self.refine(error, Op::Read))
            }
            answer => answer.map_err(|error| self.refine(error, Op::Read)),
        }
    }

    /// `POST` a new order. Sent once.
    pub fn place(&self, path: &str, body: &Value) -> Result<Value> {
        self.ready()?;
        self.http
            .post(path, body)
            .map(data_of)
            .map_err(|error| self.written(error, Op::Place))
    }

    /// `PATCH` an order. Sent once.
    pub fn change(&self, path: &str, body: &Value) -> Result<Value> {
        self.ready()?;
        self.http
            .patch(path, body)
            .map(data_of)
            .map_err(|error| self.written(error, Op::Change))
    }

    /// `DELETE` an order. Sent once.
    pub fn cancel(&self, path: &str) -> Result<Value> {
        self.ready()?;
        self.http
            .delete(path)
            .map(data_of)
            .map_err(|error| self.written(error, Op::Cancel))
    }

    /// A failed write. It is never sent again; a token that was refused is dropped, so that the
    /// next request signs in anew.
    fn written(&self, error: BrokerError, op: Op) -> BrokerError {
        if error.kind == ErrorKind::Auth {
            self.signer.invalidate();
        }
        self.refine(error, op)
    }

    /// Signs in before a write, so that a failure to do so is known to have sent nothing.
    fn ready(&self) -> Result<()> {
        match self.signer.token() {
            Ok(_) => Ok(()),
            Err(error) if error.kind == ErrorKind::Auth => Err(error),
            Err(error) => Err(self.clean(
                BrokerError::new(
                    ErrorKind::Invalid,
                    format!("Could not sign in to {}. Nothing was sent.", self.label),
                )
                .with_detail(error.detail),
            )),
        }
    }

    /// The message tastytrade sent, which the shared client wrote into the detail as
    /// `METHOD path -> HTTP 422: message`.
    fn message_of(error: &BrokerError) -> String {
        error
            .detail
            .split_once("-> HTTP ")
            .and_then(|(_, after)| after.split_once(": "))
            .map_or_else(String::new, |(_, note)| note.to_owned())
    }

    fn refine(&self, error: BrokerError, op: Op) -> BrokerError {
        let message = Self::message_of(&error);
        let code = error.code.clone();
        let refined = match error.kind {
            ErrorKind::Auth => BrokerError::new(ErrorKind::Auth, signer::refused(self.label)),
            ErrorKind::Permission => BrokerError::new(
                ErrorKind::Permission,
                format!(
                    "{} does not let this sign-in do that: {}. Placing orders needs a grant with the trade scope and authority over the account.",
                    self.label,
                    echo(&message)
                ),
            ),
            ErrorKind::NotFound if op.writes() => match (op, code.is_some()) {
                (Op::Change | Op::Cancel, true) => BrokerError::new(
                    ErrorKind::NotFound,
                    format!("{} has no such open order.", self.label),
                ),
                _ => BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    format!(
                        "{} could not say what became of the request. It may have been carried out.",
                        self.label
                    ),
                ),
            },
            ErrorKind::Rejected if op.writes() => {
                let what = match op {
                    Op::Place => "the order",
                    Op::Change => "the change",
                    Op::Cancel => "the cancel",
                    Op::Read => "the request",
                };
                BrokerError::new(
                    ErrorKind::Rejected,
                    format!("{} refused {what}: {}.", self.label, echo(&message)),
                )
            }
            ErrorKind::Rejected => BrokerError::new(
                ErrorKind::Rejected,
                format!("{} refused the request: {}.", self.label, echo(&message)),
            ),
            ErrorKind::RateLimited { retry_after_ms } => BrokerError::new(
                ErrorKind::RateLimited {
                    retry_after_ms: retry_after_ms.or(Some(2_000)),
                },
                format!(
                    "{} is rate limiting this sign-in. Wait a moment.",
                    self.label
                ),
            ),
            // Everything else is the shared client's own answer, unchanged.
            _ => return self.clean(error),
        };
        let mut refined = refined.with_detail(error.detail);
        if let Some(code) = code {
            refined = refined.with_code(code);
        }
        self.clean(refined)
    }

    /// An error with everything that identifies a credential taken out, and tastytrade's text made
    /// safe.
    pub fn clean(&self, mut error: BrokerError) -> BrokerError {
        let strip = |text: &str| self.safe(text);
        error.user_text = strip(&error.user_text);
        error.detail = strip(&error.detail);
        error.code = error.code.as_deref().map(strip);
        error
    }

    /// Text of tastytrade's made safe to show: no control characters, cut short, no credential.
    pub fn safe(&self, text: &str) -> String {
        let flat = flatten(text);
        let cut: String = flat.chars().take(ECHO_LIMIT + 300).collect();
        self.http.scrubber().scrub(&cut)
    }
}

fn data_of(mut value: Value) -> Value {
    match value.get_mut("data") {
        Some(data) => data.take(),
        None => Value::Null,
    }
}

fn flatten(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text tastytrade sent, for a sentence: flattened, shortened, with no final full stop.
fn echo(message: &str) -> String {
    let flat: String = flatten(message).chars().take(ECHO_LIMIT).collect();
    let flat = flat.trim().trim_end_matches('.').to_owned();
    if flat.is_empty() {
        "no reason was given".to_owned()
    } else {
        flat
    }
}
