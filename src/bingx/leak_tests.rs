//! No key, secret key, signature or listen key may reach anything that leaves the adapter: an
//! error, its detail, its code, a `Debug` print, a stream event or a runtime snapshot. The servers
//! here echo everything they were sent (a gateway or a proxy may, and a signature travels in the
//! address of a `GET` and in the body of a `POST`, where an echo would find it), which is the worst
//! a broker could do.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Bingx;
use super::fake::{API_KEY, SECRET_KEY, credentials};
use super::signer::BingxSigner;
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
/// Every listen key these servers handed out.
const LISTEN_KEY: &str = "leakyListenKey0123456789abcdefghij";

fn assert_clean(text: &str, context: &str) {
    for signature in SIGNATURES.lock().unwrap().iter() {
        assert!(
            !text.contains(signature),
            "{context} leaked a signature: {text}"
        );
    }
    for secret in [API_KEY, SECRET_KEY, LISTEN_KEY] {
        assert!(
            !text.contains(secret),
            "{context} leaked a credential: {text}"
        );
    }
}

fn learn_signature(request: &RecordedRequest) {
    for text in [request.query(), request.body.as_str()] {
        if let Some((_, signature)) = text.rsplit_once("signature=") {
            let signature = signature.split('&').next().unwrap_or_default();
            if !signature.is_empty() {
                SIGNATURES.lock().unwrap().push(signature.to_owned());
            }
        }
    }
}

/// What a server that repeats the request back would say: method, address, key, body.
fn echo(request: &RecordedRequest) -> String {
    learn_signature(request);
    format!(
        "{} {} key={} body={}",
        request.method,
        request.target,
        request.header("x-bx-apikey").unwrap_or(""),
        request.body
    )
}

/// The echo as an error in BingX's envelope, with the code a refusal carries.
fn hostile_code(code: i64, request: &RecordedRequest) -> Reply {
    Reply::json(
        200,
        serde_json::json!({"code": code, "msg": echo(request), "timestamp": 1}).to_string(),
    )
}

fn hostile_status(status: u16, request: &RecordedRequest) -> Reply {
    Reply::json(
        status,
        serde_json::json!({"msg": echo(request), "message": echo(request)}).to_string(),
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
        r#"{"code":0,"msg":"","data":{"serverTime":1700000000000}}"#,
    )
}

#[test]
fn errors_from_an_echoing_server_carry_no_credential_on_connect() {
    for status in [400_u16, 401, 403, 404, 418, 429, 500, 502] {
        let server = MockServer::start(move |request| {
            if request.path() == "/openApi/swap/v2/server/time" {
                return time();
            }
            hostile_status(status, request)
        });
        let error = Bingx
            .connect(&credentials(), &env(&server))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &format!("a {status} on connect"));
    }
    for code in [
        100_001, 100_004, 100_410, 100_412, 100_413, 100_419, 100_421, 100_500, 100_202, 100_404,
        999_999,
    ] {
        let server = MockServer::start(move |request| {
            if request.path() == "/openApi/swap/v2/server/time" {
                return time();
            }
            hostile_code(code, request)
        });
        let error = Bingx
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
        "/openApi/swap/v2/server/time" => time(),
        "/openApi/account/v1/uid" => Reply::json(200, r#"{"code":0,"msg":"","data":{"uid":"9"}}"#),
        "/openApi/spot/v1/account/balance" if reads.fetch_add(1, Ordering::SeqCst) == 0 => {
            Reply::json(200, r#"{"code":0,"msg":"","data":{"balances":[]}}"#)
        }
        "/openApi/v1/account/apiPermissions" => {
            Reply::json(200, r#"{"apiKey":"x","permissions":[1,2]}"#)
        }
        _ => match code {
            Some(code) => hostile_code(code, request),
            None => hostile_status(status, request),
        },
    })
}

#[test]
fn a_refused_order_a_failed_read_a_failed_cancel_and_a_refused_preview_carry_no_credential() {
    for (code, status) in [
        (Some(100_202), 200),
        (Some(100_400), 200),
        (Some(100_404), 200),
        (Some(999_999), 200),
        (None, 400),
        (None, 500),
    ] {
        let server = hostile_after_connect(code, status);
        let connection = Bingx
            .connect(&credentials(), &env(&server))
            .expect("connect");
        let order = ClientOrderId::new(CLIENT);
        let mut errors = vec![
            connection.place(&draft(), &order).unwrap_err(),
            connection.balances().unwrap_err(),
            connection.open_orders().unwrap_err(),
            connection.fee_summary().unwrap_err(),
            connection
                .order(&OrderId::new("BTC-USDT:1797949790285000001"))
                .unwrap_err(),
        ];
        errors.extend(connection.find_by_client_id(&order, 0).err());
        errors.extend(connection.fills(&Default::default(), None).err());
        errors.extend(connection.order_history(&Default::default(), None).err());
        for error in &errors {
            assert_clean(&shown(error), &format!("code {code:?} status {status}"));
        }
        // A cancel reports what became of the order in a sentence of its own.
        let results = connection
            .cancel(&[OrderId::new("BTC-USDT:1797949790285000001")])
            .map(|results| format!("{results:?}"))
            .unwrap_or_else(|error| shown(&error));
        assert_clean(&results, "a cancel");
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
        if request.path() == "/openApi/swap/v2/server/time" {
            return time();
        }
        hostile_code(100_413, request)
    });
    let config = RuntimeConfig::new(
        env(&server),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(&Bingx, credentials(), config);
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
    let signer = BingxSigner::new(API_KEY, SECRET_KEY);
    assert_clean(&format!("{signer:?}"), "BingxSigner");
    let parts = RequestParts {
        method: "GET",
        host: "open-api.bingx.com",
        path: "/openApi/spot/v1/trade/openOrders",
        query: "timestamp=1",
        body: "",
    };
    assert_eq!(signer.headers(&parts).unwrap().len(), 1);
}

/// A server of the listen key, and a WebSocket that quotes the whole address (key included) back
/// in a refusal of the subscription.
// The handshake callback of `tungstenite` returns a large `Err` (its own signature).
#[allow(clippy::result_large_err)]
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
                let mut target = String::new();
                let Ok(mut socket) = tungstenite::accept_hdr(
                    stream,
                    |request: &tungstenite::handshake::server::Request, response| {
                        request.uri().to_string().clone_into(&mut target);
                        Ok(response)
                    },
                ) else {
                    return;
                };
                while let Ok(message) = socket.read() {
                    if let tungstenite::Message::Text(_) = message {
                        let reply = serde_json::json!({"code": 100_500,
                            "msg": format!("bad subscription at {target}\n\t{SECRET_KEY} {API_KEY}")});
                        let _ = socket.send(tungstenite::Message::text(reply.to_string()));
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    (format!("ws://{address}/market"), seen)
}

#[derive(Default)]
struct Collect(Mutex<Vec<StreamEvent>>);
impl EventSink for Collect {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[test]
fn a_refusal_that_quotes_the_address_shows_no_credential_or_listen_key() {
    let (url, seen) = hostile_socket();
    let rest = MockServer::start(|request| match request.path() {
        "/openApi/user/auth/userDataStream" => {
            Reply::json(200, format!(r#"{{"listenKey":"{LISTEN_KEY}"}}"#))
        }
        "/openApi/swap/v2/server/time" => time(),
        "/openApi/account/v1/uid" => Reply::json(200, r#"{"code":0,"msg":"","data":{"uid":"9"}}"#),
        "/openApi/spot/v1/account/balance" => {
            Reply::json(200, r#"{"code":0,"msg":"","data":{"balances":[]}}"#)
        }
        "/openApi/v1/account/apiPermissions" => {
            Reply::json(200, r#"{"apiKey":"x","permissions":[1,2]}"#)
        }
        _ => Reply::json(404, "{}"),
    });
    let connection = Bingx
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(rest.url.clone())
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
        assert!(reason.contains("bad subscription"), "{reason}");
        assert_clean(&reason, "a stream reason");
    }
    assert!(!events.contains(&StreamEvent::Connected));
}
