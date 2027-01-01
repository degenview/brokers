//! No API key, secret or signature may reach anything that leaves the adapter: an error, its
//! detail, its code, a `Debug` print, a stream event. The servers here echo everything they were
//! sent, headers included, which is the worst a broker (or a proxy) could do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::fake::{API_KEY, API_SECRET, BitvavoExchange, credentials};
use super::{Bitvavo, signer};
use crate::adapter::{Broker, Env};
use crate::error::BrokerError;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, ProductId, Side, TimeInForce,
};
use crate::testing::conformance::Exchange;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

/// The signatures the echoing server has been sent: none may come back out.
type Seen = Arc<Mutex<Vec<String>>>;

fn assert_clean(text: &str, context: &str, signatures: &Seen) {
    for secret in [API_KEY, API_SECRET] {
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

/// What a server that repeats the request back would say.
fn echo(request: &RecordedRequest) -> String {
    format!(
        "{} {} key={} signature={} timestamp={} secret={} body={}",
        request.method,
        request.target,
        request.header("bitvavo-access-key").unwrap_or(""),
        request.header("bitvavo-access-signature").unwrap_or(""),
        request.header("bitvavo-access-timestamp").unwrap_or(""),
        API_SECRET,
        request.body
    )
}

fn hostile(status: u16, request: &RecordedRequest, seen: &Seen) -> Reply {
    if let Some(signature) = request.header("bitvavo-access-signature") {
        seen.lock().unwrap().push(signature.to_owned());
    }
    let echoed = echo(request);
    Reply::json(
        status,
        serde_json::json!({"errorCode": 205, "error": echoed, "message": echoed}).to_string(),
    )
}

fn env(server: &MockServer) -> Env {
    Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(Duration::from_millis(1))
}

fn draft() -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTC-EUR"),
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

const CLIENT: &str = "11111111-1111-4111-8111-111111111111";

#[test]
fn errors_from_an_echoing_server_carry_no_credential_on_connect() {
    for status in [400_u16, 401, 403, 404, 409, 429, 500, 502, 503] {
        let seen = Seen::default();
        let shared = Arc::clone(&seen);
        let server = MockServer::start(move |request| hostile(status, request, &shared));
        let error = Bitvavo
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("connect {status}"), &seen);
    }
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential_after_connecting() {
    for status in [400_u16, 403, 404, 409, 429, 500, 503] {
        let seen = Seen::default();
        let shared = Arc::clone(&seen);
        // The time, the balance and the open orders are honest; everything else echoes.
        let server = MockServer::start(move |request| {
            match request.path() {
            "/v2/time" => Reply::json(
                200,
                serde_json::json!({"time": crate::adapter::Clock::now_ms(&crate::adapter::SystemClock)})
                    .to_string(),
            ),
            "/v2/balance" => Reply::json(200, "[]"),
            "/v2/ordersOpen" if request.query() == "market=BTC-EUR" => Reply::json(200, "[]"),
            _ => hostile(status, request, &shared),
        }
        });
        let connection = Bitvavo.connect(&credentials(), &env(&server)).unwrap();
        let id = OrderId::new("BTC-EUR:11111111-1111-4111-8111-111111111111");
        let market = ProductId::new("BTC-EUR");
        let mut errors: Vec<BrokerError> = Vec::new();
        errors.extend(
            connection
                .place(&draft(), &ClientOrderId::new(CLIENT))
                .err(),
        );
        errors.extend(connection.order(&id).err());
        errors.extend(connection.open_orders().err());
        errors.extend(connection.balances().err());
        errors.extend(connection.products().err());
        errors.extend(connection.product(&market).err());
        errors.extend(connection.quote(&market).err());
        errors.extend(connection.preview(&draft()).err());
        errors.extend(connection.fee_summary().err());
        errors.extend(
            connection
                .fills(
                    &crate::model::orders::FillFilter {
                        product: Some(market.clone()),
                        ..Default::default()
                    },
                    None,
                )
                .err(),
        );
        errors.extend(
            connection
                .order_history(
                    &crate::model::orders::HistoryFilter {
                        product: Some(market.clone()),
                        ..Default::default()
                    },
                    None,
                )
                .err(),
        );
        errors.extend(
            connection
                .find_by_client_id(&ClientOrderId::new(CLIENT), 0)
                .err(),
        );
        match connection.cancel(std::slice::from_ref(&id)) {
            Ok(results) => assert_clean(
                &format!("{results:?}"),
                &format!("cancel results {status}"),
                &seen,
            ),
            Err(error) => errors.push(error),
        }
        assert!(!errors.is_empty(), "the echoing server failed some calls");
        for error in errors {
            assert_clean(
                &shown(&error),
                &format!("a call that failed with {status}"),
                &seen,
            );
        }
    }
}

#[test]
fn nothing_prints_a_credential() {
    let exchange = BitvavoExchange::start();
    let connection = exchange
        .broker()
        .connect(
            &exchange.credentials(),
            &exchange.env(Arc::new(crate::adapter::SystemClock)),
        )
        .unwrap();
    let none = Seen::default();
    assert_clean(
        &format!("{:?}", exchange.credentials()),
        "credentials",
        &none,
    );
    assert_clean(&format!("{:?}", connection.session()), "session", &none);
    let signer =
        signer::BitvavoSigner::new(API_KEY, API_SECRET, Arc::new(crate::adapter::SystemClock));
    let login = signer.websocket_login();
    none.lock().unwrap().push(login.signature.clone());
    assert_clean(&format!("{signer:?}"), "signer", &none);
    assert_clean(&format!("{login:?}"), "login", &none);
    assert_clean(
        &format!("{:?}", connection.balances().unwrap()),
        "balances",
        &none,
    );
}

#[test]
fn a_server_that_echoes_the_secret_into_the_stream_does_not_get_it_into_a_reason() {
    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }
    let exchange = BitvavoExchange::start();
    let connection = exchange
        .broker()
        .connect(
            &exchange.credentials(),
            &exchange.env(Arc::new(crate::adapter::SystemClock)),
        )
        .unwrap();
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sink
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, StreamEvent::Connected))
    {
        assert!(std::time::Instant::now() < deadline, "connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The signature the stream authenticated with is the one an echoing server would repeat.
    let signature = exchange
        .stream
        .requests()
        .iter()
        .find_map(|r| r["signature"].as_str().map(str::to_owned))
        .expect("the authentication was sent");
    exchange.stream.push_raw(
        &serde_json::json!({"event": "error", "errorCode": 400,
            "error": format!("bad {API_KEY}, {API_SECRET} and {signature}")})
        .to_string(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let reason = loop {
        let found = sink.0.lock().unwrap().iter().find_map(|e| match e {
            StreamEvent::Disconnected { reason } => Some(reason.clone()),
            _ => None,
        });
        if let Some(reason) = found {
            break reason;
        }
        assert!(std::time::Instant::now() < deadline, "disconnected");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(reason.contains("bad"), "{reason}");
    let seen = Seen::default();
    seen.lock().unwrap().push(signature);
    assert_clean(&reason, "a disconnect reason", &seen);
    handle.stop();
}
