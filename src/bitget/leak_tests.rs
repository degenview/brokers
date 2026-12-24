//! No key, secret, passphrase or signature may reach anything that leaves the adapter: an error, its
//! detail or code, a `Debug` print or a stream event. The server here echoes everything it was sent,
//! which is the worst a broker could do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Bitget;
use super::fake::{API_KEY, PASSPHRASE, SECRET_KEY, credentials};
use crate::adapter::{Broker, Env};
use crate::error::BrokerError;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

type Signatures = Arc<Mutex<Vec<String>>>;

fn echo(request: &RecordedRequest, signatures: &Signatures) -> String {
    let sign = request.header("access-sign").unwrap_or_default();
    if !sign.is_empty() {
        signatures.lock().unwrap().push(sign.to_owned());
    }
    format!(
        "{} {} key={} pass={} sign={sign} body={}",
        request.method,
        request.target,
        request.header("access-key").unwrap_or_default(),
        request.header("access-passphrase").unwrap_or_default(),
        request.body
    )
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential() {
    let answers: [(u16, &str); 9] = [
        (400, "40009"),
        (400, "25202"),
        (400, "999999"),
        (401, "40037"),
        (403, "40014"),
        (429, "429"),
        (500, "45001"),
        (200, "40012"),
        (200, "999999"),
    ];
    for (status, code) in answers {
        let signatures = Signatures::default();
        let seen = Arc::clone(&signatures);
        let server = MockServer::start(move |request| {
            if request.path() == "/api/v2/public/time" {
                return Reply::json(
                    200,
                    r#"{"code":"00000","data":{"serverTime":"1700000000000"}}"#,
                );
            }
            let echoed = echo(request, &seen);
            Reply::json(
                status,
                serde_json::json!({"code": code, "msg": echoed, "data": null}).to_string(),
            )
        });
        let env = Env::default()
            .with_loopback_base_url(server.url.clone())
            .with_request_gap(Duration::from_millis(1));
        let error: BrokerError = Bitget
            .connect(&credentials(), &env)
            .err()
            .expect("connect fails");
        let shown = format!("{error} | {} | {:?} | {error:?}", error.detail, error.code);
        for secret in [API_KEY, SECRET_KEY, PASSPHRASE] {
            assert!(!shown.contains(secret), "{status} {code} leaked: {shown}");
        }
        for signature in signatures.lock().unwrap().iter() {
            assert!(
                !shown.contains(signature),
                "{status} {code} leaked: {shown}"
            );
        }
    }
}
