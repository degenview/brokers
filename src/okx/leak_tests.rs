//! No key, secret key, passphrase or signature may reach anything that leaves the adapter: an
//! error, its detail, its code, a `Debug` print, a stream event or a runtime snapshot. The servers
//! here echo everything they were sent, which is the worst a broker (or a proxy) could do.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::Okx;
use super::fake::{API_KEY, OkxExchange, PASSPHRASE, SECRET_KEY, credentials};
use super::signer::{FixedClock, OkxSigner};
use crate::adapter::{Broker, Env};
use crate::auth::{RequestParts, RequestSigner};
use crate::model::pending::MemoryJournal;
use crate::model::reducer::Notice;
use crate::model::types::{ClientOrderId, OrderDraft, OrderKind, ProductId, Side, TimeInForce};
use crate::runtime::{BrokerRuntime, NoticeSink, RuntimeConfig, Status, Waker};
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

/// Every signature a request in these tests carried: made per request, so the scrubber cannot know
/// it beforehand, and an echo of it must still not get out.
static SIGNATURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn assert_clean(text: &str, context: &str) {
    let signatures = SIGNATURES.lock().unwrap().clone();
    for signature in signatures {
        assert!(
            !text.contains(&signature),
            "{context} leaked a signature: {text}"
        );
    }
    for secret in [API_KEY, SECRET_KEY, PASSPHRASE] {
        assert!(
            !text.contains(secret),
            "{context} leaked a credential: {text}"
        );
    }
}

/// What a server that repeats the request back would say: method, address, key, passphrase,
/// signature, body.
fn echo(request: &RecordedRequest) -> String {
    if let Some(signature) = request.header("ok-access-sign") {
        SIGNATURES.lock().unwrap().push(signature.to_owned());
    }
    format!(
        "{} {} key={} pass={} sign={} body={}",
        request.method,
        request.target,
        request.header("ok-access-key").unwrap_or(""),
        request.header("ok-access-passphrase").unwrap_or(""),
        request.header("ok-access-sign").unwrap_or(""),
        request.body
    )
}

/// The echo as an error in OKX's envelope, with the status OKX uses for it.
fn hostile_error(status: u16, code: &str, request: &RecordedRequest) -> Reply {
    let echoed = echo(request);
    Reply::json(
        status,
        serde_json::json!({"code": code, "msg": echoed, "data": []}).to_string(),
    )
}

/// An order failure: top-level code `1` and the reason in the row, as OKX writes it.
fn hostile_row(code: &str, request: &RecordedRequest) -> Reply {
    let echoed = echo(request);
    Reply::json(
        200,
        serde_json::json!({"code": "1", "msg": echoed,
            "data": [{"sCode": code, "sMsg": echoed, "ordId": "", "clOrdId": echoed}]})
        .to_string(),
    )
}

fn hostile_status(status: u16, request: &RecordedRequest) -> Reply {
    Reply::json(
        status,
        serde_json::json!({"msg": echo(request), "error": echo(request)}).to_string(),
    )
}

fn env(server: &MockServer) -> Env {
    Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(Duration::from_millis(1))
}

fn draft() -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTC-USDT"),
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

fn now_ms() -> i64 {
    use crate::adapter::{Clock, SystemClock};
    SystemClock.now_ms()
}

fn time() -> Reply {
    Reply::json(
        200,
        format!(
            r#"{{"code":"0","msg":"","data":[{{"ts":"{}"}}]}}"#,
            now_ms()
        ),
    )
}

const CONFIG: &str =
    r#"{"code":"0","msg":"","data":[{"uid":"44332211","acctLv":"1","perm":"read_only,trade"}]}"#;
const NO_BALANCES: &str = r#"{"code":"0","msg":"","data":[{"details":[]}]}"#;

#[test]
fn errors_from_an_echoing_server_carry_no_credential_on_connect() {
    for status in [400_u16, 401, 403, 404, 429, 500, 502, 503] {
        let server = MockServer::start(move |request| {
            if request.path() == "/api/v5/public/time" {
                return time();
            }
            hostile_status(status, request)
        });
        let error = Okx
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("a {status} on connect"));
    }
    // OKX's own envelope, at the statuses it uses and at 200, for codes it names and ones it does not.
    for (status, code) in [
        (401_u16, "50111"),
        (401, "50113"),
        (401, "50119"),
        (401, "50105"),
        (403, "50110"),
        (200, "50120"),
        (429, "50011"),
        (200, "50013"),
        (503, "50001"),
        (200, "59999"),
        (200, "0"),
        (200, ""),
    ] {
        let server = MockServer::start(move |request| {
            if request.path() == "/api/v5/public/time" {
                return time();
            }
            hostile_error(status, code, request)
        });
        let error = Okx
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("{status} {code:?} on connect"));
    }
    // A body that is not JSON at all.
    let server = MockServer::start(|request| {
        if request.path() == "/api/v5/public/time" {
            return time();
        }
        Reply::json(200, echo(request))
    });
    let error = Okx.connect(&credentials(), &env(&server)).err().unwrap();
    assert_clean(&shown(&error), "a body that is not JSON");
    // A time that cannot be read.
    let server = MockServer::start(|request| Reply::json(200, echo(request)));
    let error = Okx.connect(&credentials(), &env(&server)).err().unwrap();
    assert_clean(&shown(&error), "an unreadable time");
}

/// Healthy enough to connect, hostile on everything after.
fn hostile_after_connect(make: fn(&RecordedRequest) -> Reply) -> MockServer {
    let balances = Arc::new(AtomicUsize::new(0));
    MockServer::start(move |request| match request.path() {
        "/api/v5/public/time" => time(),
        "/api/v5/account/config" => Reply::json(200, CONFIG),
        "/api/v5/account/balance" if balances.fetch_add(1, Ordering::SeqCst) == 0 => {
            Reply::json(200, NO_BALANCES)
        }
        _ => make(request),
    })
}

fn all_failures(connection: &dyn crate::adapter::Connection) -> Vec<crate::error::BrokerError> {
    let order = crate::model::types::OrderId::new("BTC-USDT:312269865356374016");
    let mut errors = vec![
        connection
            .place(&draft(), &ClientOrderId::new(CLIENT))
            .unwrap_err(),
        connection.balances().unwrap_err(),
        connection.open_orders().unwrap_err(),
        connection.order(&order).unwrap_err(),
        connection.products().unwrap_err(),
        connection.product(&ProductId::new("BTC-USDT")).unwrap_err(),
        connection.quote(&ProductId::new("BTC-USDT")).unwrap_err(),
        connection.fee_summary().unwrap_err(),
        connection
            .find_by_client_id(&ClientOrderId::new(CLIENT), 0)
            .unwrap_err(),
        connection
            .find_submission(&ClientOrderId::new(CLIENT), &ProductId::new("BTC-USDT"), 0)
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
        ("a hostile 401 refusal", |r| hostile_error(401, "50113", r)),
        ("a hostile 200 refusal", |r| hostile_row("51000", r)),
        ("a hostile 200 unknown", |r| hostile_error(200, "59999", r)),
        ("a hostile 200 fault", |r| hostile_error(200, "50001", r)),
        ("a hostile rate limit", |r| hostile_error(429, "50011", r)),
    ] {
        let server = hostile_after_connect(make);
        let connection = Okx.connect(&credentials(), &env(&server)).expect("connect");
        for error in all_failures(connection.as_ref()) {
            assert_clean(&shown(&error), name);
        }
        if let Ok(preview) = connection.preview(&draft()) {
            assert_clean(&format!("{preview:?}"), &format!("{name}: a preview"));
        }
        // What was sent really did carry the secrets, so the echo above was a real test.
        let sent = server.requests();
        let signed = sent
            .iter()
            .find(|r| r.path() == "/api/v5/trade/cancel-order")
            .expect("a cancel was sent");
        let echoed = echo(signed);
        assert!(
            echoed.contains(API_KEY) && echoed.contains(PASSPHRASE),
            "{echoed}"
        );
    }
}

#[test]
fn an_order_write_that_fails_carries_no_credential_and_is_sent_once() {
    for make in [
        (|r: &RecordedRequest| hostile_status(502, r)) as fn(&RecordedRequest) -> Reply,
        |r| hostile_status(400, r),
        |r| hostile_row("51000", r),
        |r| hostile_row("51016", r),
        |r| hostile_error(200, "50001", r),
        |r| hostile_error(401, "50113", r),
    ] {
        let server = hostile_after_connect(make);
        let connection = Okx.connect(&credentials(), &env(&server)).unwrap();
        let error = connection
            .place(&draft(), &ClientOrderId::new(CLIENT))
            .unwrap_err();
        assert_clean(&shown(&error), "a failed order");
        let sent = server.requests();
        let order = sent
            .iter()
            .find(|r| r.path() == "/api/v5/trade/order")
            .expect("the order was sent");
        assert!(echo(order).contains(API_KEY));
        assert_eq!(
            sent.iter()
                .filter(|r| r.path() == "/api/v5/trade/order" && r.method == "POST")
                .count(),
            1,
            "the order is sent once"
        );
    }
}

#[test]
fn an_amend_that_fails_carries_no_credential_either() {
    use crate::model::types::{OrderId, OrderStatus, OrderType};
    let server = hostile_after_connect(|r| hostile_row("51503", r));
    let connection = Okx.connect(&credentials(), &env(&server)).unwrap();
    let order = crate::model::types::LiveOrder {
        id: OrderId::new("BTC-USDT:312269865356374016"),
        client_id: None,
        product: ProductId::new("BTC-USDT"),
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
        if request.path() == "/api/v5/public/time" {
            return time();
        }
        hostile_error(401, "50119", request)
    });
    let config = RuntimeConfig::new(
        env(&server),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(&Okx, credentials(), config);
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

#[derive(Default)]
struct Sink(std::sync::Mutex<Vec<crate::model::events::StreamEvent>>);
impl crate::model::events::EventSink for Sink {
    fn event(&self, event: crate::model::events::StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[test]
fn a_refused_login_or_subscription_is_in_no_stream_event() {
    use crate::testing::conformance::Exchange;
    for refuse_subscription in [false, true] {
        let exchange = OkxExchange::start();
        let sink = Arc::new(Sink::default());
        let connection = Okx
            .connect(
                &credentials(),
                &exchange.env(Arc::new(crate::adapter::SystemClock)),
            )
            .unwrap();
        if refuse_subscription {
            exchange.stream.refuse_subscriptions(true);
        } else {
            // The stream's login is refused as a deleted key would be.
            exchange.rest.with_state(|s| s.revoked = true);
        }
        let mut handle = connection.open_stream(sink.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sink.0.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.stop();
        let events = format!("{:?}", sink.0.lock().unwrap());
        assert!(!events.is_empty(), "the refusal is reported");
        assert_clean(&events, "stream events");
    }
}

#[test]
fn credentials_and_the_signer_print_nothing_secret() {
    assert_clean(&format!("{:?}", credentials()), "Credentials");
    let signer = OkxSigner::new(
        API_KEY,
        SECRET_KEY,
        PASSPHRASE,
        Arc::new(FixedClock(1_704_876_947_123)),
    );
    assert_clean(&format!("{signer:?}"), "OkxSigner");
    let parts = RequestParts {
        method: "POST",
        host: "www.okx.com",
        path: "/api/v5/trade/order",
        query: "",
        body: r#"{"instId":"BTC-USDT"}"#,
    };
    let headers = signer.headers(&parts).unwrap();
    let signature = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("ok-access-sign"))
        .map(|(_, value)| value.clone())
        .expect("a signature");
    assert_clean(&format!("{signer:?}"), "a used OkxSigner");
    assert!(!format!("{signer:?}").contains(&signature));
    let login = signer.login();
    let printed = format!("{login:?}");
    assert_clean(&printed, "a login");
    assert!(!printed.contains(&login.sign), "{printed}");
}

#[test]
fn a_secret_key_that_is_empty_or_odd_is_not_repeated_in_the_error() {
    let exchange = OkxExchange::start();
    let odd = "this secret key has spaces and \u{e9}";
    let error = Okx
        .connect(
            &credentials().with("secret_key", odd),
            &Env::default()
                .with_loopback_base_url(exchange.rest.url())
                .with_request_gap(Duration::from_millis(1)),
        )
        .err();
    if let Some(error) = error {
        assert!(!shown(&error).contains(odd), "{}", shown(&error));
    }
}
