//! No key, secret key or signature may reach anything that leaves the adapter: an error, its
//! detail, its code, a `Debug` print, a stream event or a runtime snapshot. The servers here echo
//! everything they were sent (Bybit itself quotes the signed text back when a signature is wrong),
//! which is the worst a broker (or a proxy) could do.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Bybit;
use super::fake::{API_KEY, SECRET_KEY, credentials};
use super::signer::BybitSigner;
use crate::adapter::{Broker, Env, StreamTiming};
use crate::auth::{RequestParts, RequestSigner};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::pending::MemoryJournal;
use crate::model::reducer::Notice;
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, ProductId, Side, TimeInForce,
};
use crate::runtime::{BrokerRuntime, NoticeSink, RuntimeConfig, Status, Waker};
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

/// Every signature a request in these tests carried: made per request, so the scrubber cannot know
/// it beforehand, and an echo of it must still not get out.
static SIGNATURES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn assert_clean(text: &str, context: &str) {
    for signature in SIGNATURES.lock().unwrap().iter() {
        assert!(
            !text.contains(signature),
            "{context} leaked a signature: {text}"
        );
    }
    for secret in [API_KEY, SECRET_KEY] {
        assert!(
            !text.contains(secret),
            "{context} leaked a credential: {text}"
        );
    }
}

/// What a server that repeats the request back would say: method, address, key, signature, body.
fn echo(request: &RecordedRequest) -> String {
    if let Some(signature) = request.header("x-bapi-sign") {
        SIGNATURES.lock().unwrap().push(signature.to_owned());
    }
    format!(
        "{} {} key={} sign={} time={} body={}",
        request.method,
        request.target,
        request.header("x-bapi-api-key").unwrap_or(""),
        request.header("x-bapi-sign").unwrap_or(""),
        request.header("x-bapi-timestamp").unwrap_or(""),
        request.body
    )
}

/// The echo as an error in Bybit's envelope, with the code a refusal carries.
fn hostile_code(code: i64, request: &RecordedRequest) -> Reply {
    Reply::json(
        200,
        serde_json::json!({"retCode": code, "retMsg": echo(request), "result": {},
            "retExtInfo": {"echo": echo(request)}, "time": 1})
        .to_string(),
    )
}

fn hostile_status(status: u16, request: &RecordedRequest) -> Reply {
    Reply::json(
        status,
        serde_json::json!({"retMsg": echo(request), "message": echo(request)}).to_string(),
    )
}

fn env(server: &MockServer) -> Env {
    Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(Duration::from_millis(1))
}

fn draft() -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.001".parse().unwrap(),
            price: "90000.00".parse().unwrap(),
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

fn time() -> Reply {
    Reply::json(
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{},"retExtInfo":{},"time":1700000000000}"#,
    )
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential_on_connect() {
    for status in [400_u16, 401, 403, 404, 418, 429, 500, 502] {
        let server = MockServer::start(move |request| {
            if request.path() == "/v5/market/time" {
                return time();
            }
            hostile_status(status, request)
        });
        let error = Bybit
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("a {status} on connect"));
    }
    for code in [10003, 10004, 10005, 10006, 10002, 10016, 170_131, 999_999] {
        let server = MockServer::start(move |request| {
            if request.path() == "/v5/market/time" {
                return time();
            }
            hostile_code(code, request)
        });
        let error = Bybit
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("code {code} on connect"));
    }
}

/// A server healthy enough to connect and hostile on everything after.
fn hostile_after_connect(code: Option<i64>, status: u16) -> MockServer {
    let reads = Arc::new(AtomicUsize::new(0));
    MockServer::start(move |request| match request.path() {
        "/v5/market/time" => time(),
        "/v5/user/query-api" => Reply::json(
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{"readOnly":0,"userID":9,"uta":1,
                "permissions":{"Spot":["SpotTrade"],"Wallet":[]}},"time":1}"#,
        ),
        "/v5/account/wallet-balance" if reads.fetch_add(1, Ordering::SeqCst) == 0 => Reply::json(
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"coin":[]}]},"time":1}"#,
        ),
        _ => match code {
            Some(code) => hostile_code(code, request),
            None => hostile_status(status, request),
        },
    })
}

#[test]
fn a_refused_order_a_failed_read_a_failed_cancel_and_a_refused_preview_carry_no_credential() {
    for (code, status) in [
        (Some(170_131), 200),
        (Some(10_016), 200),
        (Some(999_999), 200),
        (None, 400),
        (None, 500),
    ] {
        let server = hostile_after_connect(code, status);
        let connection = Bybit
            .connect(&credentials(), &env(&server))
            .expect("connect");
        let order = ClientOrderId::new(CLIENT);
        let mut errors = vec![
            connection.place(&draft(), &order).unwrap_err(),
            connection.balances().unwrap_err(),
            connection.open_orders().unwrap_err(),
            connection.fee_summary().unwrap_err(),
            connection.order(&OrderId::new("BTCUSDT:1")).unwrap_err(),
        ];
        errors.extend(connection.find_by_client_id(&order, 0).err());
        errors.extend(connection.fills(&Default::default(), None).err());
        errors.extend(connection.order_history(&Default::default(), None).err());
        for error in &errors {
            assert_clean(&shown(error), &format!("code {code:?} status {status}"));
        }
        // A cancel reports what became of the order in a sentence of its own.
        let results = connection
            .cancel(&[OrderId::new("BTCUSDT:1")])
            .map(|results| format!("{results:?}"))
            .unwrap_or_else(|error| shown(&error));
        assert_clean(&results, "a cancel");
        // A preview with no prices is still a preview; whatever it shows carries nothing.
        if let Ok(preview) = connection.preview(&draft()) {
            assert_clean(&format!("{preview:?}"), "a preview");
        }
    }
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
        if request.path() == "/v5/market/time" {
            return time();
        }
        hostile_code(10003, request)
    });
    let config = RuntimeConfig::new(
        env(&server),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(&Bybit, credentials(), config);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(runtime.snapshot().status, Status::Failed(_)) {
        assert!(Instant::now() < deadline, "the runtime should fail");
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
fn credentials_and_the_signer_print_nothing_secret() {
    assert_clean(&format!("{:?}", credentials()), "Credentials");
    let signer = BybitSigner::new(
        API_KEY,
        SECRET_KEY,
        Arc::new(crate::testing::ManualClock::new(0)),
    );
    assert_clean(&format!("{signer:?}"), "BybitSigner");
    let parts = RequestParts {
        method: "GET",
        host: "api.bybit.com",
        path: "/v5/order/realtime",
        query: "category=spot",
        body: "",
    };
    assert_eq!(signer.headers(&parts).unwrap().len(), 4);
}

/// A WebSocket server that answers the login with a refusal quoting the whole login message back.
fn hostile_socket() -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let counter = Arc::clone(&counter);
            std::thread::spawn(move || {
                let Ok(mut socket) = tungstenite::accept(stream) else {
                    return;
                };
                while let Ok(message) = socket.read() {
                    if let tungstenite::Message::Text(text) = message {
                        // The signature inside the login is learned by the client's scrubber.
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text.as_str())
                            && let Some(signature) = value["args"][2].as_str()
                        {
                            SIGNATURES.lock().unwrap().push(signature.to_owned());
                        }
                        let reply = serde_json::json!({"success": false, "op": "auth",
                            "ret_msg": format!("bad login {}\n\t{SECRET_KEY} {API_KEY}", text.as_str())});
                        let _ = socket.send(tungstenite::Message::text(reply.to_string()));
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    (format!("ws://{address}"), seen)
}

#[derive(Default)]
struct Collect(Mutex<Vec<StreamEvent>>);
impl EventSink for Collect {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[test]
fn a_login_refusal_that_quotes_the_login_shows_no_credential_or_signature() {
    let (url, seen) = hostile_socket();
    let rest = super::fake::FakeBybit::start();
    let connection = Bybit
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(rest.url())
                .with_loopback_ws_url(url)
                .with_stream_timing(StreamTiming::fast())
                .with_request_gap(Duration::from_millis(1)),
        )
        .unwrap();
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while seen.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline, "the stream should keep trying");
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.stop();
    let events = sink.0.lock().unwrap().clone();
    let reasons: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Disconnected { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect();
    assert!(!reasons.is_empty(), "{events:?}");
    for reason in reasons {
        assert!(reason.contains("refused the login"), "{reason}");
        assert_clean(&reason, "a stream reason");
    }
    assert!(!events.contains(&StreamEvent::Connected));
}
