//! The one place this crate talks HTTP.
//!
//! * Redirects are never followed: a signed request must not be replayed at a host the broker (or
//!   anyone in between) chose.
//! * A read is retried (twice, with jittered backoff, honouring `Retry-After`); a write never is.
//!   A write that dies on the wire is [`ErrorKind::OutcomeUnknown`] and the caller must look the
//!   order up before doing anything else.
//! * Every request is signed fresh, spaced by the broker's minimum gap, and every error detail is
//!   scrubbed of credentials before it leaves this module.
//! * Every request asks the [`Network`] which route to take, so a proxy setting that changes is
//!   followed by the next request. A proxy that cannot be used stops the request; it never falls
//!   back to a direct connection.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use serde_json::Value;

use crate::auth::{RequestParts, RequestSigner};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::net::{self, Network, Route};
use crate::scrub::Scrubber;

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;
/// A read is attempted this many times in all.
const READ_ATTEMPTS: usize = 3;
/// The longest we wait because a broker asked us to, per attempt.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(5);
const DETAIL_LIMIT: usize = 500;
/// The longest a broker's stated reset time is believed, in milliseconds: a wrong or hostile
/// header must not stop a connection for hours.
const MAX_RESET_WAIT_MS: u64 = 30 * 60 * 1000;

/// Whether `url` names a loopback host exactly (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .or_else(|| url.strip_prefix("ws://"))
        .or_else(|| url.strip_prefix("wss://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// `host[:port]` of an `http(s)://host[:port]/...` URL.
fn authority_of(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Percent-encodes a query component.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `?a=1&b=2` (empty when there are no pairs). A repeated key repeats in the output, which is how
/// array parameters are sent.
pub fn query_string(pairs: &[(&str, &str)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let joined: Vec<String> = pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect();
    format!("?{}", joined.join("&"))
}

/// What a request carries in its body.
#[derive(Clone, Copy)]
enum Payload<'a> {
    None,
    Json(&'a Value),
    /// Percent-encoded `a=1&b=2`, to be signed and sent as `application/x-www-form-urlencoded`.
    Form(&'a str),
}

/// `a=1&b=2`, percent-encoded, without a leading `?`.
fn form_string(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Spaces calls at least `gap` apart.
pub struct RateLimiter {
    gap: Duration,
    next: Mutex<Instant>,
}

impl RateLimiter {
    pub fn new(gap: Duration) -> Self {
        Self {
            gap,
            next: Mutex::new(Instant::now()),
        }
    }

    /// Blocks until this call's slot arrives, then reserves the next one.
    pub fn wait(&self) {
        let slot = {
            let Ok(mut next) = self.next.lock() else {
                return;
            };
            let now = Instant::now();
            let slot = (*next).max(now);
            *next = slot + self.gap;
            slot
        };
        let now = Instant::now();
        if slot > now {
            std::thread::sleep(slot - now);
        }
    }
}

type Sleeper = dyn Fn(Duration) + Send + Sync;

/// A `ureq` agent that follows the [`Network`]'s route.
///
/// The agent (and the connection pool in it) is kept while the route stays the same and rebuilt
/// only when it changes, so pooling still works and a changed setting is followed live.
struct RoutedAgent {
    network: Arc<dyn Network>,
    /// The address routes are asked for.
    url: String,
    current: Mutex<Option<(Route, ureq::Agent)>>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
}

impl RoutedAgent {
    fn new(network: Arc<dyn Network>, url: &str) -> Self {
        Self {
            network,
            url: url.to_owned(),
            current: Mutex::new(None),
            #[cfg(test)]
            builds: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The agent for the route the network names right now. An error means the route's proxy
    /// cannot be used and nothing may be sent.
    fn agent(&self) -> Result<ureq::Agent, ureq::Error> {
        let route = self.network.route(&self.url);
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((built_for, agent)) = current.as_ref()
            && *built_for == route
        {
            return Ok(agent.clone());
        }
        let agent = build_agent(&route, Arc::clone(&self.network))?;
        #[cfg(test)]
        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *current = Some((route, agent.clone()));
        Ok(agent)
    }
}

/// An agent with this crate's request rules (no redirects, statuses are not errors) that goes
/// through `route` and looks names up as `network` says. The proxy is always set explicitly, so a
/// direct route is direct whatever the process environment says.
fn build_agent(route: &Route, network: Arc<dyn Network>) -> Result<ureq::Agent, ureq::Error> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .user_agent(concat!("degenview-brokers/", env!("CARGO_PKG_VERSION")))
        .proxy(net::to_ureq(route)?)
        .build();
    Ok(ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        NetworkResolver(network),
    ))
}

/// How many addresses `ureq`'s list holds.
const MAX_ADDRESSES: usize = 16;

/// Asks the [`Network`] for the addresses of a host, and the system when it has no answer of its
/// own.
struct NetworkResolver(Arc<dyn Network>);

impl std::fmt::Debug for NetworkResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkResolver")
    }
}

impl Resolver for NetworkResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
            Some("http") => 80,
            Some("socks4" | "socks4a" | "socks5" | "socks5h") => 1080,
            _ => 443,
        });
        let own = uri.host().and_then(|host| {
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            self.0.resolve(bare, port, *timeout.after)
        });
        let Some(answer) = own else {
            return DefaultResolver::default().resolve(uri, config, timeout);
        };
        let mut result = self.empty();
        let family = config.ip_family();
        for address in family.keep_wanted(answer?.into_iter()).take(MAX_ADDRESSES) {
            result.push(address);
        }
        if result.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(result)
        }
    }
}

/// How a broker that sends no `Retry-After` says when a blocked allowance comes back: a header
/// with a Unix time in milliseconds.
struct ResetHint {
    /// `None` for a broker that names no time at all: the fallback is the wait.
    header: Option<&'static str>,
    /// The broker's own clock now, in milliseconds, as far as this computer knows it.
    now_ms: Box<dyn Fn() -> i64 + Send + Sync>,
    /// The wait when neither the header nor the body says, in milliseconds.
    fallback_ms: u64,
    /// For a broker that also writes the time in the text of the error: reads it from the body.
    from_body: Option<fn(&str) -> Option<i64>>,
}

pub struct HttpClient {
    agent: RoutedAgent,
    base: String,
    authority: String,
    signer: Arc<dyn RequestSigner>,
    scrubber: Scrubber,
    limiter: RateLimiter,
    sleeper: Box<Sleeper>,
    reset_hint: Option<ResetHint>,
}

impl HttpClient {
    /// `base` is `https://host` with no trailing slash. Requests go where `network` routes them.
    pub fn new(
        base: &str,
        signer: Arc<dyn RequestSigner>,
        scrubber: Scrubber,
        min_gap: Duration,
        network: Arc<dyn Network>,
    ) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            agent: RoutedAgent::new(network, base),
            base: base.to_owned(),
            authority: authority_of(base).to_owned(),
            signer,
            scrubber,
            limiter: RateLimiter::new(min_gap),
            sleeper: Box::new(std::thread::sleep),
            reset_hint: None,
        }
    }

    /// For a broker that sends no `Retry-After` but names, in `header`, the Unix time in
    /// milliseconds at which a blocked allowance comes back. A rate-limited answer then carries
    /// the wait until that time (measured with `now_ms`, the broker's own clock), or
    /// `fallback_ms` when the header is missing or unreadable, so a caller waits as long as the
    /// broker said and a read is not repeated into the block.
    #[must_use]
    pub fn with_reset_header(
        mut self,
        header: &'static str,
        fallback_ms: u64,
        now_ms: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        self.reset_hint = Some(ResetHint {
            header: Some(header),
            now_ms: Box::new(now_ms),
            fallback_ms,
            from_body: None,
        });
        self
    }

    /// For a broker that blocks for a fixed time and says so only in its documentation: a
    /// rate-limited answer without a `Retry-After` carries a wait of `wait_ms`, so a read is not
    /// repeated into the block.
    #[must_use]
    pub fn with_fixed_block(mut self, wait_ms: u64) -> Self {
        self.reset_hint = Some(ResetHint {
            header: None,
            now_ms: Box::new(|| 0),
            fallback_ms: wait_ms,
            from_body: None,
        });
        self
    }

    /// For the client of [`with_reset_header`](Self::with_reset_header): a broker that, when it
    /// leaves the header out, names the Unix time in milliseconds in the text of its error. The
    /// header is believed first, this second, the fallback last.
    #[must_use]
    pub fn with_reset_in_body(mut self, parse: fn(&str) -> Option<i64>) -> Self {
        if let Some(hint) = self.reset_hint.as_mut() {
            hint.from_body = Some(parse);
        }
        self
    }

    /// Replaces how retries wait, so tests do not.
    #[must_use]
    pub fn with_sleeper(mut self, sleeper: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        self.sleeper = Box::new(sleeper);
        self
    }

    pub fn scrubber(&self) -> &Scrubber {
        &self.scrubber
    }

    /// The host (and port) tokens are made for.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// A signed GET returning the JSON body. Retried on transient failure.
    pub fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.read("GET", path, query, Payload::None)
    }

    /// One attempt of [`HttpClient::get`], for a caller that does something of its own before each
    /// (spends a weight, reads the clock) and repeats it with [`HttpClient::repeated`].
    pub fn get_once(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.once("GET", path, query, Payload::None, false)
    }

    /// A signed POST that **changes nothing** (a preview). Treated and retried like a read.
    pub fn post_read(&self, path: &str, body: &Value) -> Result<Value> {
        self.read("POST", path, &[], Payload::Json(body))
    }

    /// Like [`HttpClient::post_read`], for a broker that takes its parameters in the query string.
    pub fn post_read_query(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.read("POST", path, query, Payload::None)
    }

    /// A signed POST with its parameters form-encoded in the body that **changes nothing** (a
    /// read, or a preview). Retried like a read, and signed again for every attempt, so a nonce is
    /// never sent twice.
    pub fn post_form_read(&self, path: &str, fields: &[(&str, &str)]) -> Result<Value> {
        self.read("POST", path, &[], Payload::Form(&form_string(fields)))
    }

    /// A signed POST with its parameters form-encoded in the body that **changes state**. Never
    /// retried; every failure to complete it is reported as [`HttpClient::post`] reports it.
    pub fn post_form(&self, path: &str, fields: &[(&str, &str)]) -> Result<Value> {
        self.once("POST", path, &[], Payload::Form(&form_string(fields)), true)
    }

    /// A signed request that **changes state** (`POST`, `PUT` or `DELETE`) with its parameters in
    /// the query string and no body. Never retried; every failure to complete it is reported as
    /// [`HttpClient::post`] reports it.
    pub fn write_query(&self, method: &str, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.once(method, path, query, Payload::None, true)
    }

    /// As [`HttpClient::write_query`], for a request a venue answers with its status alone: an
    /// empty 2xx is `null`, and a body it does send is read.
    pub fn write_acknowledged(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value> {
        let (status, text) = self.send(method, path, query, Payload::None, true)?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        self.json(method, path, status, &text, true)
    }

    fn read(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        payload: Payload<'_>,
    ) -> Result<Value> {
        self.repeated(|| self.once(method, path, query, payload, false))
    }

    /// Makes a read's `attempt` until it succeeds, fails for good or has failed often enough, with
    /// a growing pause between two.
    pub fn repeated(&self, mut attempt_read: impl FnMut() -> Result<Value>) -> Result<Value> {
        let mut last = None;
        for attempt in 0..READ_ATTEMPTS {
            match attempt_read() {
                Ok(value) => return Ok(value),
                Err(error)
                    if error.is_transient()
                        && attempt + 1 < READ_ATTEMPTS
                        && !waits_longer_than_a_read_may(&error) =>
                {
                    let wait = retry_wait(&error, attempt, jitter_seed());
                    last = Some(error);
                    (self.sleeper)(wait);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| BrokerError::new(ErrorKind::Transient, "The request failed.")))
    }

    /// A signed POST with a JSON body that **changes state**. Never retried. A failure to complete
    /// the exchange, a reply that cannot be read, a redirect or any status that is not a clear
    /// refusal is [`ErrorKind::OutcomeUnknown`]: the broker may have acted. Only 400, 401, 403 and
    /// 422 (and 404/429, which are not treated as proof either way) say anything else, so an
    /// [`ErrorKind::Invalid`] from a write means that no request left the machine. A 409 on a
    /// write is **not** a refusal: it is how a broker may say "that id already exists".
    pub fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.once("POST", path, &[], Payload::Json(body), true)
    }

    /// A signed PATCH with a JSON body that **changes state**. Never retried; every failure to
    /// complete it is reported as [`HttpClient::post`] reports it.
    pub fn patch(&self, path: &str, body: &Value) -> Result<Value> {
        self.once("PATCH", path, &[], Payload::Json(body), true)
    }

    /// A signed PUT with a JSON body that **changes state**. Never retried; every failure to
    /// complete it is reported as [`HttpClient::post`] reports it.
    pub fn put(&self, path: &str, body: &Value) -> Result<Value> {
        self.once("PUT", path, &[], Payload::Json(body), true)
    }

    /// A signed DELETE that **changes state**, with no body. Never retried; every failure to
    /// complete it is reported as [`HttpClient::post`] reports it. A 204 is `Value::Null`.
    pub fn delete(&self, path: &str) -> Result<Value> {
        self.once("DELETE", path, &[], Payload::None, true)
    }

    /// A signed request that **changes state** (`POST`, `PUT`, `PATCH` or `DELETE`) with a JSON body
    /// and parameters in the query string as well, for a broker that signs both. Never retried;
    /// every failure to complete it is reported as [`HttpClient::post`] reports it.
    pub fn write_json(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: &Value,
    ) -> Result<Value> {
        self.once(method, path, query, Payload::Json(body), true)
    }

    /// A signed POST with no body that **changes state** and whose success is its status alone:
    /// what a 2xx says (plain text, nothing) is not read. Never retried; every failure is reported
    /// as [`HttpClient::post`] reports it.
    pub fn post_accepted(&self, path: &str) -> Result<()> {
        self.send("POST", path, &[], Payload::None, true)
            .map(|_| ())
    }

    /// One exchange whose successful reply is JSON.
    fn once(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        payload: Payload<'_>,
        write: bool,
    ) -> Result<Value> {
        let (status, text) = self.send(method, path, query, payload, write)?;
        // 204 No Content (as a cancel is answered) carries no JSON, and that is not an
        // unreadable reply. A 200 with nothing in it still is: it was meant to say something.
        if status == 204 && text.trim().is_empty() {
            return Ok(Value::Null);
        }
        self.json(method, path, status, &text, write)
    }

    fn json(
        &self,
        method: &str,
        path: &str,
        status: u16,
        text: &str,
        write: bool,
    ) -> Result<Value> {
        serde_json::from_str(text).map_err(|_| {
            let detail = self.detail(method, path, status, "body is not JSON");
            if write {
                // The broker answered success and we cannot read what it said: it may well
                // have acted. Never "not sent".
                BrokerError::new(
                    ErrorKind::OutcomeUnknown,
                    "The broker answered, but the reply could not be read. The order may have been placed.",
                )
                .with_detail(detail)
            } else {
                BrokerError::new(
                    ErrorKind::Invalid,
                    "The broker sent a reply that could not be read.",
                )
                .with_detail(detail)
            }
        })
    }

    /// Signs and sends one request: the status and body of a 2xx, or the error of anything else.
    fn send(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        payload: Payload<'_>,
        write: bool,
    ) -> Result<(u16, String)> {
        // Sign after the wait: a token's two minutes should not be spent queueing.
        self.limiter.wait();
        let own_query = query_string(query);
        // The JSON text is made once: a signer that signs the body signs these bytes, and these
        // bytes are what is sent.
        let json_text = match payload {
            Payload::Json(body) => body.to_string(),
            _ => String::new(),
        };
        let parts = RequestParts {
            method,
            host: &self.authority,
            path,
            query: own_query.trim_start_matches('?'),
            body: &json_text,
        };
        // A form body is signed as a whole: the signer may add to it (a nonce), and what it returns
        // is exactly what is sent.
        let (headers, form_body) = match payload {
            Payload::Form(form) => {
                let signed = self.signer.sign_form(&parts, form)?;
                (signed.headers, Some(signed.body))
            }
            _ => (self.signer.headers(&parts)?, None),
        };
        // A signature is made for this request alone, so the scrubber cannot have been told it:
        // it learns it here, before anything can echo it into an error.
        for (name, value) in &headers {
            if name.to_ascii_lowercase().contains("sign") {
                self.scrubber.learn(value);
            }
        }
        let suffix = self.signer.query_suffix(&parts)?;
        // The same for a signature a signer puts in the query or the body (`signature=<hex>`).
        for text in std::iter::once(suffix.as_str()).chain(form_body.as_deref()) {
            for (name, value) in text.split('&').filter_map(|pair| pair.split_once('=')) {
                if name.to_ascii_lowercase().contains("sign") {
                    self.scrubber.learn(value);
                }
            }
        }
        let full_query = match (own_query.is_empty(), suffix.is_empty()) {
            (_, true) => own_query,
            (true, false) => format!("?{suffix}"),
            (false, false) => format!("{own_query}&{suffix}"),
        };
        let url = format!("{}{}{}", self.base, path, full_query);
        let agent = match self.agent.agent() {
            Ok(agent) => agent,
            Err(_) => return Err(self.proxy_error(method, path)),
        };

        let result = match method {
            "GET" | "DELETE" => {
                let mut request = if method == "GET" {
                    agent.get(&url)
                } else {
                    agent.delete(&url)
                }
                .header("Accept", "application/json");
                for (name, value) in &headers {
                    request = request.header(name, value);
                }
                match payload {
                    // Only a `DELETE` gets here with a body: every read passes its own in the query.
                    Payload::Json(_) => request
                        .header("Content-Type", "application/json")
                        .force_send_body()
                        .send(json_text.as_bytes()),
                    _ => request.call(),
                }
            }
            _ => {
                let mut request = match method {
                    "PUT" => agent.put(&url),
                    "PATCH" => agent.patch(&url),
                    _ => agent.post(&url),
                }
                .header("Accept", "application/json");
                for (name, value) in &headers {
                    request = request.header(name, value);
                }
                match (payload, form_body) {
                    (_, Some(form)) => request
                        .header("Content-Type", "application/x-www-form-urlencoded")
                        .send(form.as_bytes()),
                    (Payload::Json(_), None) => request
                        .header("Content-Type", "application/json")
                        .send(json_text.as_bytes()),
                    _ => request.send_empty(),
                }
            }
        };

        let mut response = match result {
            Ok(response) => response,
            Err(error) => return Err(self.transport_error(method, path, &error, write)),
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(|seconds| seconds.saturating_mul(1000));
        let reset_header = self.reset_header(&response, status);
        let text = match response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_string()
        {
            Ok(text) => text,
            Err(error) => return Err(self.transport_error(method, path, &error, write)),
        };

        if (200..300).contains(&status) {
            return Ok((status, text));
        }
        let retry_after = retry_after.or_else(|| self.reset_wait(status, reset_header, &text));
        Err(self.status_error(method, path, status, retry_after, &text, write))
    }

    /// The reset time a rate-limited answer states in the broker's own header, if the client was
    /// told to look for one and the answer has it.
    fn reset_header(
        &self,
        response: &ureq::http::Response<ureq::Body>,
        status: u16,
    ) -> Option<i64> {
        let hint = self.reset_hint.as_ref()?;
        if !matches!(status, 418 | 429) {
            return None;
        }
        response
            .headers()
            .get(hint.header?)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<i64>().ok())
    }

    /// The wait of a rate-limited answer, if the client was told to look for one: until the
    /// header's time, else until the time in the body, else the fallback.
    fn reset_wait(&self, status: u16, header: Option<i64>, body: &str) -> Option<u64> {
        let hint = self.reset_hint.as_ref()?;
        if !matches!(status, 418 | 429) {
            return None;
        }
        let reset = header.or_else(|| hint.from_body.and_then(|parse| parse(body)));
        let wait = match reset {
            Some(at) => u64::try_from(at.saturating_sub((hint.now_ms)())).unwrap_or(0),
            None => hint.fallback_ms,
        };
        Some(wait.min(MAX_RESET_WAIT_MS))
    }

    fn detail(&self, method: &str, path: &str, status: u16, note: &str) -> String {
        self.scrubber
            .scrub(&format!("{method} {path} -> HTTP {status}: {note}"))
    }

    /// The route's proxy could not be used, so nothing was sent (not even for a write). The text
    /// of the underlying error is left out: it may quote the proxy's address and credentials.
    fn proxy_error(&self, method: &str, path: &str) -> BrokerError {
        BrokerError::new(
            ErrorKind::Invalid,
            "The proxy settings cannot be used, so nothing was sent.",
        )
        .with_detail(format!(
            "{method} {path}: the proxy could not be configured"
        ))
    }

    fn transport_error(
        &self,
        method: &str,
        path: &str,
        error: &ureq::Error,
        write: bool,
    ) -> BrokerError {
        // The transport's own text can quote the whole URL, and a signed one ends in the signature.
        let detail = self
            .scrubber
            .scrub(&without_signature(&format!("{method} {path}: {error}")));
        if write {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "The connection failed while sending the order. It may or may not have been placed.",
            )
            .with_detail(detail)
        } else {
            BrokerError::new(ErrorKind::Transient, "Could not reach the broker.")
                .with_detail(detail)
        }
    }

    fn status_error(
        &self,
        method: &str,
        path: &str,
        status: u16,
        retry_after_ms: Option<u64>,
        body: &str,
        write: bool,
    ) -> BrokerError {
        let (message, code) = error_fields(body);
        // Scrubbed before it is cut: a credential across the cut would no longer be recognised.
        let note = self.scrubber.scrub(message.as_deref().unwrap_or(body));
        let note: String = note.chars().take(DETAIL_LIMIT).collect();
        let detail = self.detail(method, path, status, &note);
        let error = match status {
            401 => BrokerError::new(
                ErrorKind::Auth,
                "The broker rejected the credentials. The key may be wrong, expired or revoked.",
            ),
            403 => BrokerError::new(
                ErrorKind::Permission,
                "These credentials do not have permission for that.",
            ),
            404 => BrokerError::new(ErrorKind::NotFound, "The broker could not find that."),
            // 418 is a 429 that was ignored: an address ban, with the time left in `Retry-After`.
            418 | 429 => BrokerError::new(
                ErrorKind::RateLimited { retry_after_ms },
                "The broker is rate limiting requests. Wait a moment.",
            ),
            // A write that was answered with a redirect reached the broker; refusing to follow it
            // does not say what the broker did first.
            300..=399 if write => BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "The broker redirected the order, which is refused. It may or may not have been placed.",
            ),
            300..=399 => BrokerError::new(
                ErrorKind::Invalid,
                "The broker redirected the request, which is refused.",
            ),
            // A conflict on a write is not a refusal. Brokers use it for "that client order id
            // already exists" (the order may be live) and for "the order changed under you", and
            // none of those says nothing happened. The record of the order stays; a lookup decides.
            409 if write => BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "The broker reported a conflict. The order may or may not have been placed or changed.",
            ),
            400 | 409 | 422 => BrokerError::new(
                ErrorKind::Rejected,
                message
                    .map(|m| self.scrubber.scrub(&m))
                    .unwrap_or_else(|| "The broker refused the request.".to_owned()),
            ),
            500..=599 if write => BrokerError::new(
                // A 5xx on a write does not say the order was not placed.
                ErrorKind::OutcomeUnknown,
                "The broker failed while handling the order. It may or may not have been placed.",
            ),
            500..=599 => {
                BrokerError::new(ErrorKind::Transient, "The broker had a problem. Try again.")
            }
            _ if write => BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "The broker sent an unexpected reply to the order. It may or may not have been placed.",
            ),
            _ => BrokerError::new(ErrorKind::Invalid, "The broker sent an unexpected reply."),
        };
        let error = error.with_detail(detail);
        match code {
            Some(code) => error.with_code(self.scrubber.scrub(&code)),
            None => error,
        }
    }
}

/// The broker's `message` and `code`/`error` fields from an error body, when it sent JSON.
fn error_fields(body: &str) -> (Option<String>, Option<String>) {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(body) else {
        return (None, None);
    };
    let text = |key: &str| {
        map.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let number = |key: &str| map.get(key).and_then(Value::as_i64).map(|n| n.to_string());
    // A broker that sends its number as `errorCode` and its words as `error` (`{"errorCode": 205,
    // "error": "Invalid parameter: price"}`): the words are the message, not the code.
    if let Some(code) = number("errorCode").or_else(|| text("errorCode")) {
        return (text("error").or_else(|| text("message")), Some(code));
    }
    // A code may be text (`UNAUTHENTICATED`) or a number (`-2010`).
    let code = text("code")
        .or_else(|| text("error"))
        .or_else(|| number("code"));
    (
        text("message")
            .or_else(|| text("msg"))
            .or_else(|| text("error_description")),
        code,
    )
}

/// `text` with the value of every `signature=` parameter taken out.
fn without_signature(text: &str) -> String {
    const KEY: &str = "signature=";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(KEY) {
        out.push_str(&rest[..at + KEY.len()]);
        out.push('…');
        rest = &rest[at + KEY.len()..];
        let skip = rest.chars().take_while(char::is_ascii_hexdigit).count();
        rest = &rest[skip..];
    }
    out.push_str(rest);
    out
}

/// A broker that says to come back later than a read may wait is not asked again meanwhile: the
/// repeats would land inside the block, and the caller is told when to try.
fn waits_longer_than_a_read_may(error: &BrokerError) -> bool {
    matches!(
        error.kind,
        ErrorKind::RateLimited { retry_after_ms: Some(ms) }
            if Duration::from_millis(ms) > MAX_RETRY_WAIT
    )
}

fn retry_wait(error: &BrokerError, attempt: usize, random: u32) -> Duration {
    if let ErrorKind::RateLimited {
        retry_after_ms: Some(ms),
    } = error.kind
    {
        return Duration::from_millis(ms).min(MAX_RETRY_WAIT);
    }
    let base_ms = 250_u64.saturating_mul(1_u64 << attempt.min(4));
    let jitter = 75 + u64::from(random % 51); // 75-125% of the base.
    Duration::from_millis(base_ms * jitter / 100).min(MAX_RETRY_WAIT)
}

fn jitter_seed() -> u32 {
    let mut bytes = [0_u8; 4];
    if getrandom::fill(&mut bytes).is_ok() {
        u32::from_le_bytes(bytes)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Direct;
    use crate::testing::mock::{MockServer, Reply};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StaticSigner;
    impl RequestSigner for StaticSigner {
        fn headers(&self, request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
            Ok(vec![(
                "Authorization".to_owned(),
                format!(
                    "Bearer test-{}-{}-{}",
                    request.method, request.host, request.path
                ),
            )])
        }
    }

    fn client(server: &MockServer) -> HttpClient {
        HttpClient::new(
            &server.url,
            Arc::new(StaticSigner),
            Scrubber::new(["hunter2-secret"]),
            Duration::ZERO,
            Arc::new(Direct),
        )
        .with_sleeper(|_| {})
    }

    #[test]
    fn loopback_urls_are_recognised_exactly() {
        for yes in [
            "http://127.0.0.1:8080",
            "http://127.0.0.1",
            "http://localhost:1/x",
            "https://localhost",
            "http://[::1]:9",
            "ws://127.0.0.1:7",
        ] {
            assert!(is_loopback_url(yes), "{yes}");
        }
        for no in [
            "https://api.example.com",
            "http://127.0.0.1.evil.example.com",
            "http://localhost.evil.example.com",
            "http://evil@127.0.0.1",
            "http://127.0.0.1@evil.example.com",
            "ftp://127.0.0.1",
            "wss://stream.example.com",
            "127.0.0.1",
            "",
        ] {
            assert!(!is_loopback_url(no), "{no}");
        }
    }

    #[test]
    fn queries_are_encoded_and_arrays_repeat() {
        assert_eq!(query_string(&[]), "");
        assert_eq!(
            query_string(&[
                ("product_ids", "BTC-USD"),
                ("product_ids", "ETH-USD"),
                ("q", "a b&c")
            ]),
            "?product_ids=BTC-USD&product_ids=ETH-USD&q=a%20b%26c"
        );
    }

    #[test]
    fn a_get_is_signed_with_the_path_and_decoded() {
        let server = MockServer::start(|_| Reply::json(200, r#"{"ok":true}"#));
        let value = client(&server).get("/v/things", &[("limit", "5")]).unwrap();
        assert_eq!(value["ok"], true);
        let seen = &server.requests()[0];
        assert_eq!(seen.target, "/v/things?limit=5");
        let auth = seen.header("authorization").unwrap();
        assert!(auth.starts_with("Bearer test-GET-127.0.0.1:"));
        // The signed path carries no query string.
        assert!(auth.ends_with("-/v/things"));
        assert!(
            seen.header("user-agent")
                .unwrap()
                .starts_with("degenview-brokers/")
        );
    }

    #[test]
    fn a_write_answered_by_its_status_reads_no_body_and_is_sent_once() {
        for (status, expected) in [
            (200, None),
            (204, None),
            (400, Some(ErrorKind::Rejected)),
            (500, Some(ErrorKind::OutcomeUnknown)),
        ] {
            let server = MockServer::start(move |_| Reply::json(status, "Cancel was submitted"));
            let answer = client(&server).post_accepted("/v/cancel/");
            assert_eq!(answer.err().map(|e| e.kind), expected, "{status}");
            assert_eq!(server.request_count(), 1, "{status}");
        }
    }

    #[test]
    fn statuses_map_to_kinds_and_errors_are_scrubbed() {
        for (status, kind) in [
            (401, ErrorKind::Auth),
            (403, ErrorKind::Permission),
            (404, ErrorKind::NotFound),
            (400, ErrorKind::Rejected),
            (500, ErrorKind::Transient),
            (302, ErrorKind::Invalid),
        ] {
            let server = MockServer::start(move |_| {
                Reply::json(
                    status,
                    r#"{"message":"bad hunter2-secret","code":"X_CODE"}"#,
                )
            });
            let error = client(&server).get("/x", &[]).unwrap_err();
            assert_eq!(error.kind, kind, "status {status}");
            assert!(!error.detail.contains("hunter2-secret"), "{}", error.detail);
            assert!(!error.to_string().contains("hunter2-secret"));
        }
        let server = MockServer::start(|_| {
            Reply::json(400, r#"{"message":"Size too small","code":"INVALID_SIZE"}"#)
        });
        let error = client(&server).get("/x", &[]).unwrap_err();
        assert_eq!(error.to_string(), "Size too small");
        assert_eq!(error.code.as_deref(), Some("INVALID_SIZE"));
    }

    #[test]
    fn reads_are_retried_and_honour_retry_after() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let server = MockServer::start(move |_| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Reply::json(429, "{}").with_header("Retry-After", "3")
            } else {
                Reply::json(200, r#"{"ok":1}"#)
            }
        });
        let waits = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&waits);
        let http = client(&server).with_sleeper(move |d| recorded.lock().unwrap().push(d));
        assert_eq!(http.get("/x", &[]).unwrap()["ok"], 1);
        assert_eq!(server.request_count(), 2);
        assert_eq!(waits.lock().unwrap().as_slice(), [Duration::from_secs(3)]);
    }

    #[test]
    fn a_wait_longer_than_a_read_may_take_is_reported_and_not_repeated_into() {
        // Retry-After of a minute: asking again after five seconds would land inside the block.
        let server = MockServer::start(|_| Reply::json(429, "{}").with_header("Retry-After", "60"));
        let waits = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&waits);
        let http = client(&server).with_sleeper(move |d| recorded.lock().unwrap().push(d));
        let error = http.get("/x", &[]).unwrap_err();
        assert_eq!(
            error.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(60_000)
            }
        );
        assert_eq!(server.request_count(), 1, "not asked again meanwhile");
        assert!(waits.lock().unwrap().is_empty());
    }

    #[test]
    fn a_reset_time_in_a_header_becomes_the_wait_measured_on_the_brokers_clock() {
        // The broker's clock reads 1_000_000; its allowance returns at 1_045_000.
        let server =
            MockServer::start(|_| Reply::json(429, "{}").with_header("x-reset-at", "1045000"));
        let http = client(&server).with_reset_header("x-reset-at", 60_000, || 1_000_000);
        let error = http.get("/x", &[]).unwrap_err();
        assert_eq!(
            error.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(45_000)
            }
        );
        assert_eq!(server.request_count(), 1);
        // A write is never repeated either way, and carries the same wait.
        let error = http.post("/x", &serde_json::json!({})).unwrap_err();
        assert_eq!(
            error.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(45_000)
            }
        );
        assert_eq!(server.request_count(), 2);
    }

    #[test]
    fn a_missing_unreadable_or_absurd_reset_header_is_a_bounded_wait() {
        for (header, expected) in [
            (None, 60_000),
            (Some("soon"), 60_000),
            // Already past: no wait to speak of, and never negative.
            (Some("5"), 0),
            // A header that says tomorrow is not believed for longer than half an hour.
            (Some("99999999999999"), 30 * 60 * 1000),
        ] {
            let server = MockServer::start(move |_| match header {
                Some(value) => Reply::json(429, "{}").with_header("x-reset-at", value),
                None => Reply::json(429, "{}"),
            });
            let http = client(&server).with_reset_header("x-reset-at", 60_000, || 1_000_000);
            let error = http.get("/x", &[]).unwrap_err();
            assert_eq!(
                error.kind,
                ErrorKind::RateLimited {
                    retry_after_ms: Some(expected)
                },
                "{header:?}"
            );
        }
        // A client that was not told to look is unchanged: no hint, so the read is repeated.
        let server =
            MockServer::start(|_| Reply::json(429, "{}").with_header("x-reset-at", "1045000"));
        let http = client(&server).with_sleeper(|_| {});
        assert!(http.get("/x", &[]).is_err());
        assert_eq!(server.request_count(), READ_ATTEMPTS);
    }

    #[test]
    fn a_reset_time_in_the_text_is_believed_after_the_header_and_before_the_fallback() {
        fn after(text: &str) -> Option<i64> {
            text.split_once("until ")?
                .1
                .trim_end_matches(['}', '"'])
                .parse()
                .ok()
        }
        // No header: the body names 1_030_000 on a broker clock reading 1_000_000.
        let server =
            MockServer::start(|_| Reply::json(429, r#"{"error":"blocked until 1030000"}"#));
        let http = client(&server)
            .with_reset_header("x-reset-at", 60_000, || 1_000_000)
            .with_reset_in_body(after);
        let error = http.get("/x", &[]).unwrap_err();
        assert_eq!(
            error.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(30_000)
            }
        );
        assert_eq!(server.request_count(), 1, "not asked again into the block");
        // The header wins when both are there.
        let server = MockServer::start(|_| {
            Reply::json(429, r#"{"error":"blocked until 1030000"}"#)
                .with_header("x-reset-at", "1045000")
        });
        let http = client(&server)
            .with_reset_header("x-reset-at", 60_000, || 1_000_000)
            .with_reset_in_body(after);
        assert_eq!(
            http.get("/x", &[]).unwrap_err().kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(45_000)
            }
        );
        // A text with no time is the fallback.
        let server = MockServer::start(|_| Reply::json(429, r#"{"error":"slow down"}"#));
        let http = client(&server)
            .with_reset_header("x-reset-at", 60_000, || 1_000_000)
            .with_reset_in_body(after);
        assert_eq!(
            http.get("/x", &[]).unwrap_err().kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(60_000)
            }
        );
    }

    #[test]
    fn a_read_gives_up_after_its_attempts() {
        let server = MockServer::start(|_| Reply::json(503, "{}"));
        let error = client(&server).get("/x", &[]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Transient);
        assert_eq!(server.request_count(), READ_ATTEMPTS);
    }

    #[test]
    fn a_write_is_never_retried_and_an_unfinished_one_is_outcome_unknown() {
        let server = MockServer::start(|_| Reply::Drop);
        let error = client(&server)
            .post("/orders", &serde_json::json!({"a": 1}))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
        assert_eq!(server.request_count(), 1, "a POST is sent once");

        let server = MockServer::start(|_| Reply::json(502, "{}"));
        let error = client(&server)
            .post("/orders", &serde_json::json!({}))
            .unwrap_err();
        assert_eq!(
            error.kind,
            ErrorKind::OutcomeUnknown,
            "a 5xx does not prove the order was refused"
        );
        assert_eq!(server.request_count(), 1);

        let server = MockServer::start(|_| Reply::json(400, r#"{"message":"no"}"#));
        let error = client(&server)
            .post("/orders", &serde_json::json!({}))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Rejected, "a 4xx is a clear refusal");
    }

    #[test]
    fn a_json_write_carries_its_query_and_its_body_and_is_sent_once() {
        for method in ["POST", "DELETE"] {
            let server = MockServer::start(|_| Reply::json(502, "{}"));
            let error = client(&server)
                .write_json(
                    method,
                    "/x",
                    &[("timestamp", "7")],
                    &serde_json::json!({"id": 1}),
                )
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
            let sent = server.requests();
            assert_eq!(sent.len(), 1, "a write is never repeated");
            assert_eq!(sent[0].method, method);
            assert_eq!(sent[0].query(), "timestamp=7");
            assert_eq!(sent[0].body, r#"{"id":1}"#);
            assert_eq!(sent[0].header("content-type"), Some("application/json"));
        }
    }

    #[test]
    fn a_fixed_block_is_waited_out_and_a_read_is_not_repeated_into_it() {
        let server = MockServer::start(|_| Reply::json(429, "{}"));
        let error = client(&server)
            .with_fixed_block(60_000)
            .get("/x", &[])
            .unwrap_err();
        assert_eq!(
            error.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(60_000)
            }
        );
        assert_eq!(server.request_count(), 1);
    }

    /// Signs a form by putting a counter first and a checksum of what it signed in a header, so a
    /// test can tell whether the bytes sent are the bytes signed.
    struct FormSigner(AtomicUsize);
    impl RequestSigner for FormSigner {
        fn headers(&self, _: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
            Ok(Vec::new())
        }
        fn sign_form(&self, _: &RequestParts<'_>, form: &str) -> Result<crate::auth::SignedForm> {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let body = format!("n={n}&{form}");
            Ok(crate::auth::SignedForm {
                headers: vec![("X-Signed".to_owned(), body.len().to_string())],
                body,
            })
        }
    }

    fn form_client(server: &MockServer) -> HttpClient {
        HttpClient::new(
            &server.url,
            Arc::new(FormSigner(AtomicUsize::new(0))),
            Scrubber::new(["hunter2-secret"]),
            Duration::ZERO,
            Arc::new(Direct),
        )
        .with_sleeper(|_| {})
    }

    #[test]
    fn a_form_is_sent_as_exactly_the_text_the_signer_returned() {
        let server = MockServer::start(|_| Reply::json(200, r#"{"ok":true}"#));
        form_client(&server)
            .post_form("/x", &[("a", "1 2"), ("b", "x&y=z")])
            .unwrap();
        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "POST");
        assert_eq!(sent[0].body, "n=1&a=1%202&b=x%26y%3Dz");
        assert_eq!(
            sent[0].header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(
            sent[0].header("x-signed"),
            Some(sent[0].body.len().to_string().as_str())
        );
        assert!(sent[0].query().is_empty(), "nothing rides on the address");
    }

    #[test]
    fn a_form_write_is_sent_once_and_a_form_read_is_signed_again_for_each_attempt() {
        let server = MockServer::start(|_| Reply::json(502, "{}"));
        let error = form_client(&server)
            .post_form("/x", &[("a", "1")])
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
        assert_eq!(server.request_count(), 1, "a write is never repeated");

        let server = MockServer::start(|_| Reply::json(502, "{}"));
        let _ = form_client(&server).post_form_read("/x", &[("a", "1")]);
        let sent = server.requests();
        assert!(sent.len() > 1, "a read is retried");
        let bodies: std::collections::HashSet<_> = sent.iter().map(|r| r.body.clone()).collect();
        assert_eq!(bodies.len(), sent.len(), "never the same signed body twice");
    }

    #[test]
    fn a_write_the_broker_answered_in_a_way_we_cannot_read_may_have_been_placed() {
        // Success status, body cut off or not JSON.
        for body in ["", "not json", r#"{"success":tr"#] {
            let body = body.to_owned();
            let server = MockServer::start(move |_| Reply::json(200, body.clone()));
            let error = client(&server)
                .post("/orders", &serde_json::json!({}))
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{error:?}");
            assert_eq!(server.request_count(), 1);
        }
        // A redirect or a status nobody listed: the request was delivered.
        for status in [302_u16, 307, 405, 402] {
            let server = MockServer::start(move |_| {
                Reply::json(status, "{}").with_header("Location", "http://127.0.0.1:1/elsewhere")
            });
            let error = client(&server)
                .post("/orders", &serde_json::json!({}))
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "HTTP {status}");
            assert_eq!(server.request_count(), 1, "HTTP {status}");
        }
        // Reads keep their own answers: nothing was changed, so nothing is unknown.
        let server = MockServer::start(|_| Reply::json(200, "not json"));
        let error = client(&server).get("/x", &[]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        let server = MockServer::start(|_| Reply::json(200, "not json"));
        let error = client(&server)
            .post_read("/orders/preview", &serde_json::json!({}))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
    }

    #[test]
    fn a_post_carries_its_json_body() {
        let server = MockServer::start(|_| Reply::json(200, "{}"));
        client(&server)
            .post("/orders", &serde_json::json!({"client_order_id": "abc"}))
            .unwrap();
        let seen = &server.requests()[0];
        assert_eq!(seen.method, "POST");
        assert_eq!(seen.header("content-type"), Some("application/json"));
        assert!(seen.body.contains("\"client_order_id\":\"abc\""));
    }

    #[test]
    fn a_put_carries_its_json_body_and_is_never_repeated() {
        let server = MockServer::start(|_| Reply::json(500, "{}"));
        let error = client(&server)
            .put("/order", &serde_json::json!({"amount": "1"}))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
        let seen = server.requests();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "PUT");
        assert_eq!(seen[0].header("content-type"), Some("application/json"));
        assert!(seen[0].body.contains("\"amount\":\"1\""));
    }

    #[test]
    fn redirects_are_not_followed() {
        let server = MockServer::start(|_| {
            Reply::json(302, "{}").with_header("Location", "http://127.0.0.1:1/elsewhere")
        });
        let error = client(&server).get("/x", &[]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn the_limiter_spaces_calls() {
        let limiter = RateLimiter::new(Duration::from_millis(40));
        let start = Instant::now();
        limiter.wait();
        limiter.wait();
        limiter.wait();
        assert!(start.elapsed() >= Duration::from_millis(80));
    }
}

/// The client follows the route its [`Network`] names.
#[cfg(test)]
mod route_tests {
    use super::*;
    use crate::net::{Proxy, ProxyProtocol};
    use crate::testing::mock::{MockServer, Reply};
    use crate::testing::network::{ConnectProxy, ScriptedNetwork};
    use std::net::Ipv4Addr;
    use std::process::Command;
    use std::sync::atomic::Ordering;

    struct NoSignature;
    impl RequestSigner for NoSignature {
        fn headers(&self, _request: &RequestParts<'_>) -> Result<Vec<(String, String)>> {
            Ok(Vec::new())
        }
    }

    fn server() -> MockServer {
        MockServer::start(|_| Reply::json(200, r#"{"ok":true}"#))
    }

    fn client(server: &MockServer, network: Arc<dyn Network>) -> HttpClient {
        HttpClient::new(
            &server.url,
            Arc::new(NoSignature),
            Scrubber::new(std::iter::empty::<&str>()),
            Duration::ZERO,
            network,
        )
        .with_sleeper(|_| {})
    }

    fn builds(client: &HttpClient) -> usize {
        client.agent.builds.load(Ordering::SeqCst)
    }

    #[test]
    fn a_request_through_a_proxy_is_tunnelled_to_the_server() {
        let server = server();
        let proxy = ConnectProxy::start();
        let network = Arc::new(ScriptedNetwork::new(proxy.route()));
        let value = client(&server, network).get("/v/things", &[]).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(server.requests()[0].target, "/v/things");
        let lines = proxy.request_lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let target = server.url.trim_start_matches("http://");
        assert_eq!(lines[0], format!("CONNECT {target} HTTP/1.1"));
    }

    #[test]
    fn a_route_that_changes_is_followed_by_the_next_request() {
        let server = server();
        let proxy = ConnectProxy::start();
        let network = Arc::new(ScriptedNetwork::new(Route::Direct));
        let client = client(&server, network.clone());

        client.get("/a", &[]).unwrap();
        assert!(proxy.request_lines().is_empty());
        network.set_route(proxy.route());
        client.get("/b", &[]).unwrap();
        assert_eq!(proxy.request_lines().len(), 1);
        network.set_route(Route::Direct);
        client.get("/c", &[]).unwrap();
        assert_eq!(proxy.request_lines().len(), 1);
        assert_eq!(server.request_count(), 3);
    }

    #[test]
    fn the_agent_is_rebuilt_only_when_the_route_changes() {
        let server = server();
        let proxy = ConnectProxy::start();
        let network = Arc::new(ScriptedNetwork::new(Route::Direct));
        let client = client(&server, network.clone());

        for path in ["/a", "/b", "/c"] {
            client.get(path, &[]).unwrap();
        }
        assert_eq!(builds(&client), 1);
        assert_eq!(network.routes_asked(), 3, "asked once per request");
        network.set_route(proxy.route());
        client.get("/d", &[]).unwrap();
        client.get("/e", &[]).unwrap();
        assert_eq!(builds(&client), 2);
    }

    #[test]
    fn an_unusable_proxy_stops_every_request_and_nothing_is_sent() {
        let server = server();
        let broken = Route::Proxy(Proxy::new(ProxyProtocol::Http, "bad host/", 8080));
        let client = client(&server, Arc::new(ScriptedNetwork::new(broken)));

        let read = client.get("/x", &[]).unwrap_err();
        let write = client.post("/x", &serde_json::json!({})).unwrap_err();
        assert_eq!(read.kind, ErrorKind::Invalid);
        assert_eq!(
            write.kind,
            ErrorKind::Invalid,
            "a write that never left is not unknown"
        );
        assert_eq!(server.request_count(), 0);
    }

    /// A client for `server`'s port under another host name.
    fn named_client(server: &MockServer, host: &str, network: Arc<dyn Network>) -> HttpClient {
        let port = server.url.rsplit_once(':').unwrap().1;
        HttpClient::new(
            &format!("http://{host}:{port}"),
            Arc::new(NoSignature),
            Scrubber::new(["hunter2-secret"]),
            Duration::ZERO,
            network,
        )
        .with_sleeper(|_| {})
    }

    #[test]
    fn the_networks_own_lookup_decides_where_a_request_goes() {
        let server = server();
        let network = Arc::new(
            ScriptedNetwork::new(Route::Direct).resolving_to([Ipv4Addr::LOCALHOST.into()]),
        );
        let client = named_client(&server, "broker.invalid", network.clone());
        assert_eq!(client.get("/a", &[]).unwrap()["ok"], true);
        assert_eq!(network.resolved(), ["broker.invalid"]);
    }

    #[test]
    fn a_lookup_the_network_fails_is_not_asked_of_the_system_instead() {
        let server = server();
        // The system would find `localhost`.
        let failing = ScriptedNetwork::new(Route::Direct).failing_resolve("no answer");
        let error = named_client(&server, "localhost", Arc::new(failing))
            .get("/a", &[])
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Transient);
        let nothing = ScriptedNetwork::new(Route::Direct).resolving_to([]);
        assert!(
            named_client(&server, "localhost", Arc::new(nothing))
                .get("/a", &[])
                .is_err()
        );
        assert_eq!(server.request_count(), 0);
    }

    #[test]
    fn behind_a_proxy_only_the_proxys_name_is_looked_up() {
        let server = server();
        let proxy = ConnectProxy::start();
        let Route::Proxy(at) = proxy.route() else {
            panic!("a proxy route");
        };
        let named = Route::Proxy(Proxy::new(ProxyProtocol::Http, "proxy.invalid", at.port()));
        let network =
            Arc::new(ScriptedNetwork::new(named).resolving_to([Ipv4Addr::LOCALHOST.into()]));
        client(&server, network.clone()).get("/a", &[]).unwrap();
        assert_eq!(network.resolved(), ["proxy.invalid"]);
        assert_eq!(proxy.request_lines().len(), 1);
    }

    /// `ureq` reads `*_PROXY` variables for an agent built without a proxy; a direct route must
    /// not. Run in a child process, because a test cannot set variables for itself.
    const ENV_CHILD: &str = "http::route_tests::direct_agent_has_no_proxy_whatever_the_environment";

    #[test]
    fn a_direct_route_is_direct_even_when_a_proxy_variable_is_set() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", ENV_CHILD, "--ignored", "--nocapture"])
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .output()
            .expect("run the test binary");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "the child test did not pass:\n{stdout}"
        );
    }

    /// The body of [`a_direct_route_is_direct_even_when_a_proxy_variable_is_set`]; ignored so it
    /// only runs in the child process that has the variable.
    #[test]
    #[ignore = "runs in a child process with ALL_PROXY set"]
    fn direct_agent_has_no_proxy_whatever_the_environment() {
        let defaults = ureq::Agent::config_builder().build();
        assert!(
            defaults.proxy().is_some(),
            "the variable must be visible to ureq"
        );
        let agent = build_agent(&Route::Direct, Arc::new(crate::net::Direct)).unwrap();
        assert!(agent.config().proxy().is_none());
    }

    #[test]
    fn a_text_code_wins_over_a_number_and_a_signature_is_never_quoted() {
        let (message, code) =
            error_fields(r#"{"error":"UNAUTHENTICATED","code":16,"message":"no"}"#);
        assert_eq!(code.as_deref(), Some("UNAUTHENTICATED"));
        assert_eq!(message.as_deref(), Some("no"));
        let (message, code) = error_fields(r#"{"code":-2010,"msg":"refused"}"#);
        assert_eq!(code.as_deref(), Some("-2010"));
        assert_eq!(message.as_deref(), Some("refused"));
        assert_eq!(
            without_signature("GET /x?a=1&signature=0123abcdEF9 bad uri, signature=ff"),
            "GET /x?a=1&signature=… bad uri, signature=…"
        );
    }

    #[test]
    fn a_numeric_error_code_is_the_code_and_the_words_beside_it_are_the_message() {
        let (message, code) =
            error_fields(r#"{"errorCode":205,"error":"Invalid parameter: price"}"#);
        assert_eq!(code.as_deref(), Some("205"));
        assert_eq!(message.as_deref(), Some("Invalid parameter: price"));
        let (message, code) = error_fields(r#"{"errorCode":"E1","message":"no"}"#);
        assert_eq!(code.as_deref(), Some("E1"));
        assert_eq!(message.as_deref(), Some("no"));
    }
}
