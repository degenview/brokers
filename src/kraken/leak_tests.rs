//! No key, private key, signature, nonce-bearing body or stream token may reach anything that
//! leaves the adapter: an error, its detail, its code, a `Debug` print, or a runtime snapshot.
//! The servers here echo everything they were sent, which is the worst a broker (or a proxy)
//! could do.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::Kraken;
use super::fake::{API_KEY, KrakenExchange, PRIVATE_KEY, credentials};
use super::signer::KrakenSigner;
use crate::adapter::{Broker, Env};
use crate::auth::{RequestParts, RequestSigner};
use crate::model::pending::MemoryJournal;
use crate::model::reducer::Notice;
use crate::model::types::{ClientOrderId, OrderDraft, OrderKind, ProductId, Side, TimeInForce};
use crate::runtime::{BrokerRuntime, NoticeSink, RuntimeConfig, Status, Waker};
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

fn assert_clean(text: &str, context: &str) {
    for secret in [API_KEY, PRIVATE_KEY] {
        assert!(
            !text.contains(secret),
            "{context} leaked a credential: {text}"
        );
    }
    // A nonce parameter may be named, but never with a number after it.
    for (at, _) in text.match_indices("nonce=") {
        assert!(
            !text[at + 6..].starts_with(|c: char| c.is_ascii_digit()),
            "{context} leaked a signed body: {text}"
        );
    }
}

/// What a server that repeats the request back would say: method, address, key, signature, body.
fn echo(request: &RecordedRequest) -> String {
    format!(
        "{} {} key={} sign={} body={}",
        request.method,
        request.target,
        request.header("api-key").unwrap_or(""),
        request.header("api-sign").unwrap_or(""),
        request.body
    )
}

/// The echo as an error in Kraken's envelope, at HTTP 200 as Kraken sends them.
fn hostile_error(request: &RecordedRequest, prefix: &str) -> Reply {
    let echoed = format!("{prefix}{}", echo(request));
    Reply::json(
        200,
        serde_json::json!({"error": [echoed], "result": {"error": echoed}}).to_string(),
    )
}

fn hostile_status(status: u16, request: &RecordedRequest) -> Reply {
    Reply::json(
        status,
        serde_json::json!({"error": [echo(request)], "message": echo(request)}).to_string(),
    )
}

fn env(server: &MockServer) -> Env {
    Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(Duration::from_millis(1))
}

fn draft() -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTC/USD"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.001".parse().unwrap(),
            price: "90000.0".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

const CLIENT: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

fn shown(error: &crate::error::BrokerError) -> String {
    format!("{error} | {} | {:?} | {error:?}", error.detail, error.code)
}

const TIME: &str = r#"{"error":[],"result":{"unixtime":1700000000}}"#;

#[test]
fn errors_from_an_echoing_server_carry_no_credential_on_connect() {
    for status in [400_u16, 401, 403, 404, 429, 500, 502, 503] {
        let server = MockServer::start(move |request| {
            if request.path() == "/0/public/Time" {
                return Reply::json(200, TIME);
            }
            hostile_status(status, request)
        });
        let error = Kraken
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("a {status} on connect"));
    }
    // The same at HTTP 200, with the refusals Kraken names and with ones it does not.
    for prefix in [
        "EAPI:Invalid key:",
        "EAPI:Invalid signature:",
        "EAPI:Invalid nonce:",
        "EGeneral:Permission denied:",
        "EAPI:Rate limit exceeded:",
        "EService:Unavailable:",
        "ENeverSeen:",
        "",
    ] {
        let server = MockServer::start(move |request| {
            if request.path() == "/0/public/Time" {
                return Reply::json(200, TIME);
            }
            hostile_error(request, prefix)
        });
        let error = Kraken
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("{prefix:?} on connect"));
    }
    // And a body that is not JSON at all.
    let server = MockServer::start(|request| {
        if request.path() == "/0/public/Time" {
            return Reply::json(200, TIME);
        }
        Reply::json(200, echo(request))
    });
    let error = Kraken.connect(&credentials(), &env(&server)).err().unwrap();
    assert_clean(&shown(&error), "a body that is not JSON");
}

/// Healthy enough to connect, hostile on everything after.
fn hostile_after_connect(make: fn(&RecordedRequest) -> Reply) -> MockServer {
    let balances = Arc::new(AtomicUsize::new(0));
    MockServer::start(move |request| match request.path() {
        "/0/public/Time" => Reply::json(200, TIME),
        "/0/private/GetApiKeyInfo" => Reply::json(
            200,
            r#"{"error":[],"result":{"permissions":["query-funds","query-open-trades","query-closed-trades","modify-trades","close-trades","create-ws-token"],"iban":"AB12"}}"#,
        ),
        "/0/private/BalanceEx" if balances.fetch_add(1, Ordering::SeqCst) == 0 => {
            Reply::json(200, r#"{"error":[],"result":{}}"#)
        }
        _ => make(request),
    })
}

fn all_failures(connection: &dyn crate::adapter::Connection) -> Vec<crate::error::BrokerError> {
    let order = crate::model::types::OrderId::new("OABCDE-FGHIJ-KLMNOP");
    let mut errors = vec![
        connection
            .place(&draft(), &ClientOrderId::new(CLIENT))
            .unwrap_err(),
        connection.balances().unwrap_err(),
        connection.open_orders().unwrap_err(),
        connection.order(&order).unwrap_err(),
        connection.products().unwrap_err(),
        connection.quote(&ProductId::new("BTC/USD")).unwrap_err(),
        connection.fee_summary().unwrap_err(),
        connection
            .find_by_client_id(&ClientOrderId::new(CLIENT), 0)
            .unwrap_err(),
        connection
            .order_history(&crate::model::orders::HistoryFilter::default(), None)
            .unwrap_err(),
        connection
            .fills(&crate::model::orders::FillFilter::default(), None)
            .unwrap_err(),
    ];
    // A cancel reports per order; a hard failure is an error, a soft one is in the result.
    match connection.cancel(std::slice::from_ref(&order)) {
        Err(error) => errors.push(error),
        Ok(results) => assert_clean(&format!("{results:?}"), "cancel results"),
    }
    errors
}

#[test]
fn every_failed_call_after_connecting_carries_no_credential() {
    for (name, make) in [
        (
            "a hostile 400",
            (|r| hostile_status(400, r)) as fn(&RecordedRequest) -> Reply,
        ),
        ("a hostile 500", |r| hostile_status(500, r)),
        ("a hostile 200 refusal", |r| {
            hostile_error(r, "EOrder:Invalid order:")
        }),
        ("a hostile 200 unknown", |r| hostile_error(r, "EWhat:")),
        ("a hostile 200 fault", |r| {
            hostile_error(r, "EService:Unavailable:")
        }),
    ] {
        let server = hostile_after_connect(make);
        let connection = Kraken
            .connect(&credentials(), &env(&server))
            .expect("connect");
        for error in all_failures(connection.as_ref()) {
            assert_clean(&shown(&error), name);
        }
        // A refused preview is shown to the user as a problem.
        if let Ok(preview) = connection.preview(&draft()) {
            assert_clean(&format!("{preview:?}"), &format!("{name}: a preview"));
        }
        // And what was sent really did carry the secrets, so the echo above was a real test.
        let sent = server.requests();
        let signed = sent
            .iter()
            .find(|r| r.path() == "/0/private/CancelOrder")
            .expect("a cancel was sent");
        assert!(echo(signed).contains(API_KEY) && echo(signed).contains("nonce="));
    }
}

#[test]
fn an_order_write_and_a_preview_that_fail_carry_no_credential() {
    // The market list is served honestly so the order itself is what is refused.
    let pairs = serde_json::json!({"error": [], "result": super::fake::pairs_json()}).to_string();
    for make in [
        (|r: &RecordedRequest| hostile_status(502, r)) as fn(&RecordedRequest) -> Reply,
        |r| hostile_status(400, r),
        |r| hostile_error(r, "EOrder:Invalid arguments:"),
        |r| hostile_error(r, "EService:Unavailable:"),
        |r| hostile_error(r, "EGeneral:Internal error:"),
    ] {
        let pairs = pairs.clone();
        let balances = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start(move |request| match request.path() {
            "/0/public/Time" => Reply::json(200, TIME),
            "/0/public/AssetPairs" => Reply::json(200, pairs.clone()),
            "/0/private/GetApiKeyInfo" => Reply::json(
                200,
                r#"{"error":[],"result":{"permissions":["query-funds","query-open-trades","query-closed-trades","modify-trades","close-trades","create-ws-token"],"iban":"AB12"}}"#,
            ),
            "/0/private/BalanceEx" if balances.fetch_add(1, Ordering::SeqCst) == 0 => {
                Reply::json(200, r#"{"error":[],"result":{}}"#)
            }
            _ => make(request),
        });
        let connection = Kraken.connect(&credentials(), &env(&server)).unwrap();
        let error = connection
            .place(&draft(), &ClientOrderId::new(CLIENT))
            .unwrap_err();
        assert_clean(&shown(&error), "a failed order");
        if let Ok(preview) = connection.preview(&draft()) {
            assert_clean(&format!("{preview:?}"), "a failed preview");
        }
        let sent = server.requests();
        let order = sent
            .iter()
            .find(|r| r.path() == "/0/private/AddOrder")
            .expect("the order was sent");
        assert!(echo(order).contains(API_KEY) && echo(order).contains("nonce="));
        assert_eq!(
            sent.iter()
                .filter(|r| r.path() == "/0/private/AddOrder" && !r.body.contains("validate"))
                .count(),
            1,
            "the order is sent once"
        );
    }
}

#[test]
fn an_amend_that_fails_carries_no_credential_either() {
    use crate::model::types::{OrderId, OrderStatus, OrderType};
    let server = hostile_after_connect(|r| hostile_error(r, "EOrder:Invalid order:"));
    let connection = Kraken.connect(&credentials(), &env(&server)).unwrap();
    let order = crate::model::types::LiveOrder {
        id: OrderId::new("OABCDE-FGHIJ-KLMNOP"),
        client_id: None,
        product: ProductId::new("BTC/USD"),
        side: Side::Buy,
        order_type: OrderType::Limit,
        status: OrderStatus::Open,
        tif: Some(TimeInForce::GoodTilCancelled),
        size: Some(crate::model::types::OrderSize::Base(
            "0.001".parse().unwrap(),
        )),
        limit_price: Some("90000.0".parse().unwrap()),
        stop_price: None,
        stop_direction: None,
        post_only: false,
        filled_size: Default::default(),
        filled_value: Default::default(),
        average_price: None,
        fees: Default::default(),
        created_ms: None,
        updated_ms: None,
        reason: None,
        acts_on: Default::default(),
        stop_triggered: false,
    };
    let change = crate::model::orders::OrderChange {
        price: Some("89000.0".parse().unwrap()),
        ..Default::default()
    };
    let error = connection.amend(&order, &change).unwrap_err();
    assert_clean(&shown(&error), "an amend");
}

struct Quiet;
impl Waker for Quiet {
    fn wake(&self) {}
}
impl NoticeSink for Quiet {
    fn notice(&self, _: Notice) {}
}

#[test]
fn a_runtime_that_loses_its_key_shows_no_credential_anywhere() {
    let server = MockServer::start(|request| {
        if request.path() == "/0/public/Time" {
            return Reply::json(200, TIME);
        }
        hostile_error(request, "EAPI:Invalid key:")
    });
    let config = RuntimeConfig::new(
        env(&server),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(&Kraken, credentials(), config);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !matches!(runtime.snapshot().status, Status::Failed(_)) {
        assert!(
            std::time::Instant::now() < deadline,
            "the runtime should fail on a refused key"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let snapshot = runtime.snapshot();
    assert_clean(&format!("{snapshot:?}"), "the snapshot");
    assert_clean(
        &snapshot.last_error.clone().unwrap_or_default(),
        "last_error",
    );
    runtime.stop();
}

#[test]
fn a_stream_token_is_in_no_error_or_reason() {
    // The token request answers with a token; the stream refuses it and quotes it back.
    let exchange = KrakenExchange::start();
    exchange.stream.refuse_subscriptions(true);
    let sink = Arc::new(Sink::default());
    let connection = Kraken
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(exchange.rest.url())
                .with_loopback_ws_url(exchange.stream.url.clone())
                .with_stream_timing(crate::adapter::StreamTiming::fast())
                .with_request_gap(Duration::from_millis(1)),
        )
        .unwrap();
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sink.0.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.stop();
    let tokens = exchange.rest.with_state(|s| s.tokens.clone());
    assert!(!tokens.is_empty());
    let events = format!("{:?}", sink.0.lock().unwrap());
    assert!(!events.is_empty());
    for token in tokens {
        assert!(!events.contains(&token), "a token leaked: {events}");
    }
    assert_clean(&events, "stream events");
}

#[derive(Default)]
struct Sink(std::sync::Mutex<Vec<crate::model::events::StreamEvent>>);
impl crate::model::events::EventSink for Sink {
    fn event(&self, event: crate::model::events::StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[test]
fn credentials_and_the_signer_print_nothing_secret() {
    assert_clean(&format!("{:?}", credentials()), "Credentials");
    let signer = KrakenSigner::new(
        API_KEY,
        PRIVATE_KEY,
        Arc::new(crate::testing::ManualClock::new(0)),
    )
    .unwrap();
    assert_clean(&format!("{signer:?}"), "KrakenSigner");
    // Even after signing, with the signature kept to be taken out of text.
    let parts = RequestParts {
        method: "POST",
        host: "api.kraken.com",
        path: "/0/private/Balance",
        query: "",
        body: "",
    };
    let signed = signer.sign_form(&parts, "").unwrap();
    let signature = signed.headers[1].1.clone();
    assert_clean(&format!("{signer:?}"), "a used KrakenSigner");
    assert!(!format!("{signer:?}").contains(&signature));
    let echoed = signer.redact(&format!("sign {signature} body {}", signed.body));
    assert!(!echoed.contains(&signature), "{echoed}");
    assert_clean(&echoed, "a redacted echo");
}

#[test]
fn a_private_key_that_is_not_valid_is_not_repeated_in_the_error() {
    let exchange = KrakenExchange::start();
    let junk = "this-private-key-is-not-base64-at-all!";
    let error = Kraken
        .connect(
            &credentials().with("private_key", junk),
            &Env::default().with_loopback_base_url(exchange.rest.url()),
        )
        .err()
        .unwrap();
    assert!(!shown(&error).contains(junk));
}
