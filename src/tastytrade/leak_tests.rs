//! No client secret, refresh token or access token may reach anything that leaves the adapter: an error, its detail, its
//! code, a `Debug` print, a stream event. The servers here echo everything they were sent, which
//! is the worst a broker (or a proxy) could do.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use super::fake::{CLIENT_SECRET, REFRESH_TOKEN, TastytradeExchange, credentials};
use super::{Tastytrade, TastytradeSandbox};
use crate::adapter::{Broker, Env};
use crate::error::BrokerError;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, ProductId, Side, TimeInForce,
};
use crate::testing::conformance::Exchange;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

fn assert_clean(text: &str, context: &str) {
    for secret in [CLIENT_SECRET, REFRESH_TOKEN, ACCESS_TOKEN] {
        assert!(
            !text.contains(secret),
            "{context} leaked a credential: {text}"
        );
    }
}

const ACCESS_TOKEN: &str = "opaque-access-token-9876543210";

/// What a server that repeats the request back would say.
fn echo(request: &RecordedRequest) -> String {
    format!(
        "{} {} authorization={} body={}",
        request.method,
        request.target,
        request.header("authorization").unwrap_or(""),
        request.body
    )
}

fn hostile(status: u16, request: &RecordedRequest) -> Reply {
    let echoed = echo(request);
    Reply::json(
        status,
        serde_json::json!({"error": {"code": echoed, "message": echoed}}).to_string(),
    )
}

/// An honest sign-in and account; `rest` answers everything else.
fn server(rest: impl Fn(&RecordedRequest) -> Reply + Send + Sync + 'static) -> MockServer {
    MockServer::start(move |request| match request.path() {
        "/oauth/token" => Reply::json(
            200,
            serde_json::json!({"access_token": ACCESS_TOKEN, "expires_in": 900}).to_string(),
        ),
        "/customers/me/accounts" => Reply::json(
            200,
            r#"{"data":{"items":[{"account":{"account-number":"5WT00001"},"authority-level":"owner"}]}}"#,
        ),
        "/accounts/5WT00001/trading-status" => Reply::json(200, r#"{"data":{}}"#),
        "/accounts/5WT00001/balances" => Reply::json(200, r#"{"data":{"cash-balance":"100.00"}}"#),
        _ => rest(request),
    })
}

fn env(server: &MockServer) -> Env {
    Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(Duration::from_millis(1))
}

fn draft() -> OrderDraft {
    OrderDraft {
        product: ProductId::new("AAPL"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "1".parse().unwrap(),
            price: "150.00".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
    }
}

fn shown(error: &BrokerError) -> String {
    format!("{error} | {} | {:?} | {error:?}", error.detail, error.code)
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential_on_connect() {
    for status in [400_u16, 401, 403, 404, 422, 429, 500, 502, 503] {
        let server = MockServer::start(move |request| hostile(status, request));
        for broker in [&Tastytrade as &dyn Broker, &TastytradeSandbox] {
            let error = broker
                .connect(&credentials(), &env(&server))
                .err()
                .expect("connect fails");
            assert_clean(&shown(&error), &format!("connect {status}"));
        }
    }
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential_after_connecting() {
    for status in [400_u16, 401, 403, 404, 409, 422, 429, 500, 503] {
        // The sign-in and the account are honest; everything else echoes.
        let server = server(move |request| hostile(status, request));
        let connection = Tastytrade.connect(&credentials(), &env(&server)).unwrap();
        let id = OrderId::new("1234");
        let mut errors: Vec<BrokerError> = Vec::new();
        errors.extend(connection.place(&draft(), &ClientOrderId::new("c-1")).err());
        errors.extend(connection.order(&id).err());
        errors.extend(connection.open_orders().err());
        errors.extend(connection.products().err());
        errors.extend(connection.product(&ProductId::new("AAPL")).err());
        errors.extend(connection.quote(&ProductId::new("AAPL")).err());
        errors.extend(connection.preview(&draft()).err());
        errors.extend(
            connection
                .fills(&crate::model::orders::FillFilter::default(), None)
                .err(),
        );
        errors.extend(
            connection
                .order_history(&crate::model::orders::HistoryFilter::default(), None)
                .err(),
        );
        errors.extend(
            connection
                .find_by_client_id(&ClientOrderId::new("c-1"), 0)
                .err(),
        );
        if let Ok(results) = connection.cancel(std::slice::from_ref(&id)) {
            assert_clean(&format!("{results:?}"), &format!("cancel results {status}"));
        } else if let Err(error) = connection.cancel(std::slice::from_ref(&id)) {
            errors.push(error);
        }
        for error in errors {
            assert_clean(&shown(&error), &format!("a call that failed with {status}"));
        }
    }
}

#[test]
fn nothing_prints_a_credential() {
    let exchange = TastytradeExchange::start();
    let connection = exchange
        .broker()
        .connect(
            &exchange.credentials(),
            &exchange.env(Arc::new(crate::adapter::SystemClock)),
        )
        .unwrap();
    assert_clean(&format!("{:?}", exchange.credentials()), "credentials");
    assert_clean(&format!("{:?}", connection.session()), "session");
    assert_clean(&format!("{:?}", connection.open_orders()), "orders");
    assert_clean(&format!("{:?}", connection.balances().unwrap()), "balances");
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
    let exchange = TastytradeExchange::start();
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
    exchange.stream.push_raw(
        &serde_json::json!({"status": "error", "message": format!("bad {CLIENT_SECRET} and {REFRESH_TOKEN}")})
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
    assert_clean(&reason, "a disconnect reason");
    handle.stop();
}
