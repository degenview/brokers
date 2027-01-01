//! No API key, private key or signature may reach anything that leaves the adapter: an error, its
//! detail, its code, a `Debug` print, a stream event. The server here echoes everything it was
//! sent, headers included, which is the worst a broker (or a proxy) could do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::fake::{API_KEY, MARKET, credentials, private_key};
use super::{Robinhood, signer};
use crate::adapter::{Broker, Env, StreamTiming, SystemClock};
use crate::error::BrokerError;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, ProductId, Side, TimeInForce,
};
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

/// The signatures the echoing server has been sent: none may come back out.
type Seen = Arc<Mutex<Vec<String>>>;

fn assert_clean(text: &str, context: &str, signatures: &Seen) {
    for secret in [API_KEY, private_key().as_str()] {
        assert!(
            !text.contains(secret),
            "{context} leaked a credential: {text}"
        );
    }
    for signature in signatures.lock().unwrap().iter() {
        assert!(
            !text.contains(signature.as_str()),
            "{context} leaked a signature: {text}"
        );
    }
}

/// What a server that repeats the request back would say, in Robinhood's error shape.
fn hostile(status: u16, request: &RecordedRequest, seen: &Seen) -> Reply {
    let header = |name: &str| request.header(name).unwrap_or("").to_owned();
    seen.lock().unwrap().push(header(signer::HEADER_SIGNATURE));
    let echoed = format!(
        "key={} signature={} private={}",
        header(signer::HEADER_KEY),
        header(signer::HEADER_SIGNATURE),
        private_key(),
    );
    Reply::json(
        status,
        serde_json::json!({"type": "client_error", "errors": [{"attr": null, "detail": echoed}]})
            .to_string(),
    )
    .with_header("Retry-After", "0")
}

/// A server that accepts the connection and then echoes with `status`.
fn after_connecting(status: u16, seen: &Seen) -> MockServer {
    let seen = Arc::clone(seen);
    MockServer::start(move |request| {
        if request.path() == "/api/v2/crypto/trading/accounts/" {
            return Reply::json(
                200,
                r#"{"next":null,"results":[{"account_number":"1","status":"active","fee_tier_status":{}}]}"#,
            );
        }
        hostile(status, request, &seen)
    })
}

fn env(server: &MockServer) -> Env {
    Env::default()
        .with_clock(Arc::new(SystemClock))
        .with_loopback_base_url(server.url.clone())
        .with_stream_timing(StreamTiming::fast())
        .with_request_gap(Duration::from_millis(1))
}

fn draft() -> OrderDraft {
    OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.001".parse().unwrap(),
            price: "50000".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

fn shown(error: &BrokerError) -> String {
    format!("{error} | {} | {:?} | {error:?}", error.detail, error.code)
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential_on_connect() {
    for status in [400_u16, 401, 403, 404, 409, 429, 500, 503] {
        let seen = Seen::default();
        let server = {
            let seen = Arc::clone(&seen);
            MockServer::start(move |request| hostile(status, request, &seen))
        };
        let error = Robinhood
            .connect(&credentials(), &env(&server))
            .map(|_| ())
            .expect_err("refused");
        assert_clean(&shown(&error), &format!("connect {status}"), &seen);
    }
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential_afterwards() {
    for status in [400_u16, 401, 403, 409, 422, 429, 500] {
        let seen = Seen::default();
        let server = after_connecting(status, &seen);
        let connection = Robinhood
            .connect(&credentials(), &env(&server))
            .expect("connects");
        let errors = [
            connection.products().map(|_| ()).err(),
            connection.open_orders().map(|_| ()).err(),
            connection
                .place(&draft(), &ClientOrderId::new("c-1"))
                .map(|_| ())
                .err(),
            connection.preview(&draft()).map(|_| ()).err(),
        ];
        for error in errors.into_iter().flatten() {
            assert_clean(&shown(&error), &format!("status {status}"), &seen);
        }
        let cancel = connection.cancel(&[OrderId::new("abc")]);
        assert_clean(&format!("{cancel:?}"), "cancel", &seen);
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<StreamEvent>>);

impl EventSink for Events {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[test]
fn the_order_poll_reports_no_credential() {
    let seen = Seen::default();
    let server = after_connecting(400, &seen);
    let connection = Robinhood
        .connect(&credentials(), &env(&server))
        .expect("connects");
    let events = Arc::new(Events::default());
    let mut stream = connection
        .open_stream(Arc::clone(&events) as Arc<dyn EventSink>)
        .expect("a stream");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while events.0.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "no event");
        std::thread::sleep(Duration::from_millis(10));
    }
    stream.stop();
    let said = format!("{:?}", events.0.lock().unwrap());
    assert!(said.contains("Disconnected"), "{said}");
    assert_clean(&said, "stream", &seen);
}

#[test]
fn the_signer_prints_no_key() {
    let signer = signer::RobinhoodSigner::new(API_KEY, &private_key(), Arc::new(SystemClock))
        .expect("a key");
    assert_clean(&format!("{signer:?}"), "Debug", &Seen::default());
    assert_clean(
        &format!("{:?}", credentials()),
        "credentials",
        &Seen::default(),
    );
}
