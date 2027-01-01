//! No key, secret or signature may reach anything that leaves the adapter: an error, its detail,
//! its code, a `Debug` print, a stream event or a runtime snapshot. The servers here echo
//! everything they were sent, which is the worst a broker could do.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Pionex;
use super::fake::{API_KEY, FakePionex, SECRET_KEY, credentials};
use super::signer::PionexSigner;
use crate::adapter::{Broker, Env, StreamTiming};
use crate::error::BrokerError;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::pending::MemoryJournal;
use crate::model::reducer::Notice;
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, ProductId, Side, TimeInForce,
};
use crate::runtime::{BrokerRuntime, NoticeSink, RuntimeConfig, Status, Waker};
use crate::testing::loopback::LoopbackServer;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

/// Every signature a request in these tests carried: made per request, so the scrubber cannot know
/// it beforehand, and an echo of it must still not get out.
static SIGNATURES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn assert_clean(text: &str, context: &str) {
    let signatures = SIGNATURES.lock().unwrap().clone();
    for secret in signatures
        .iter()
        .map(String::as_str)
        .chain([API_KEY, SECRET_KEY])
    {
        assert!(!text.contains(secret), "{context} leaked: {text}");
    }
}

fn shown(error: &BrokerError) -> String {
    format!("{error} | {} | {:?} | {error:?}", error.detail, error.code)
}

/// What a server that repeats the request back would say.
fn echo(request: &RecordedRequest) -> String {
    let signature = request.header("pionex-signature").unwrap_or_default();
    if !signature.is_empty() {
        SIGNATURES.lock().unwrap().push(signature.to_owned());
    }
    format!(
        "{signature} {} {} {SECRET_KEY} {}",
        request.header("pionex-key").unwrap_or_default(),
        request.target,
        request.body
    )
}

/// The echo as a refusal: in Pionex's envelope for a code, or under an HTTP status.
fn hostile(code: Option<&str>, status: u16, request: &RecordedRequest) -> Reply {
    let echo = echo(request);
    let code = code.map_or_else(|| echo.clone(), str::to_owned);
    Reply::json(
        status,
        serde_json::json!({"result": false, "code": code, "message": echo}).to_string(),
    )
}

fn env(url: &str) -> Env {
    Env::default()
        .with_loopback_base_url(url)
        .with_stream_timing(StreamTiming::fast())
        .with_request_gap(Duration::from_millis(1))
}

const CASES: [(Option<&str>, u16); 9] = [
    (Some("INVALID_SIGNATURE"), 200),
    (Some("TRADE_PARAMETER_ERROR"), 200),
    (Some("TRADE_ORDER_NOT_FOUND"), 200),
    (Some("SOMETHING_NEW"), 200),
    (None, 200),
    (None, 400),
    (None, 401),
    (None, 404),
    (None, 500),
];

#[test]
fn nothing_an_echoing_server_answers_with_carries_a_credential() {
    for (code, status) in CASES {
        let context = format!("code {code:?} status {status}");
        let server = MockServer::start(move |request| hostile(code, status, request));
        let error = Pionex
            .connect(&credentials(), &env(&server.url))
            .err()
            .expect("connect fails");
        assert_clean(&shown(&error), &context);

        // Healthy enough to connect, and hostile from then on.
        let reads = AtomicUsize::new(0);
        let server = MockServer::start(move |request| {
            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                return Reply::json(200, r#"{"result":true,"data":{"balances":[]}}"#);
            }
            hostile(code, status, request)
        });
        let connection = Pionex
            .connect(&credentials(), &env(&server.url))
            .expect("connect");
        let client = ClientOrderId::new("c-1");
        let id = OrderId::new("BTC_USDT:1797949790285000001");
        let product = ProductId::new("BTC_USDT");
        let draft = OrderDraft {
            product: product.clone(),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: "0.001".parse().unwrap(),
                price: "90000".parse().unwrap(),
                tif: TimeInForce::GoodTilCancelled,
                post_only: false,
            },
        };
        let errors = [
            connection.place(&draft, &client).unwrap_err(),
            connection.balances().unwrap_err(),
            connection.open_orders().unwrap_err(),
            connection.products().unwrap_err(),
            connection.product(&product).unwrap_err(),
            connection.quote(&product).unwrap_err(),
            connection.order(&id).unwrap_err(),
            connection.fills(&Default::default(), None).unwrap_err(),
            connection
                .order_history(&Default::default(), None)
                .unwrap_err(),
        ];
        for error in &errors {
            assert_clean(&shown(error), &context);
        }
        let found = connection.find_submission(&client, &product, 0);
        assert_clean(&format!("{found:?}"), &context);
        let cancelled = connection.cancel(&[id]);
        assert_clean(&format!("{cancelled:?}"), &context);
        let preview = connection.preview(&draft);
        assert_clean(&format!("{preview:?}"), &context);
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
    let server = MockServer::start(|request| hostile(Some("INVALID_APIKEY"), 200, request));
    let config = RuntimeConfig::new(
        env(&server.url),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(&Pionex, credentials(), config);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(runtime.snapshot().status, Status::Failed(_)) {
        assert!(Instant::now() < deadline, "the runtime should fail");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_clean(&format!("{:?}", runtime.snapshot()), "the snapshot");
    runtime.stop();
}

#[test]
fn credentials_and_the_signer_print_nothing_secret() {
    assert_clean(&format!("{:?}", credentials()), "Credentials");
    let signer = PionexSigner::new(API_KEY, SECRET_KEY);
    assert_clean(&format!("{signer:?}"), "PionexSigner");
}

#[derive(Default)]
struct Reasons(Mutex<Vec<String>>);
impl EventSink for Reasons {
    fn event(&self, event: StreamEvent) {
        if let StreamEvent::Disconnected { reason } = event {
            self.0.lock().unwrap().push(reason);
        }
    }
}

/// A socket that quotes the whole address (key and signature included) in its first message.
// The handshake callback of `tungstenite` returns a large `Err` (its own signature).
#[allow(clippy::result_large_err)]
fn quoting_socket() -> LoopbackServer {
    LoopbackServer::start(|stream| {
        let mut target = String::new();
        let callback = |request: &tungstenite::handshake::server::Request, response| {
            request.uri().to_string().clone_into(&mut target);
            Ok(response)
        };
        let Ok(mut socket) = tungstenite::accept_hdr(stream, callback) else {
            return;
        };
        if let Some((_, signature)) = target.rsplit_once("signature=") {
            SIGNATURES.lock().unwrap().push(signature.to_owned());
        }
        let _ = socket.read();
        let refusal = serde_json::json!({"type": "ERROR", "code": "INVALID_TOPIC",
            "message": format!("bad request at {target}\n\t{SECRET_KEY}")});
        let _ = socket.send(tungstenite::Message::text(refusal.to_string()));
        let _ = socket.read();
    })
}

#[test]
fn a_stream_that_quotes_its_address_shows_no_credential() {
    let rest = FakePionex::start();
    let socket = quoting_socket();
    let connection = Pionex
        .connect(
            &credentials(),
            &env(rest.url()).with_loopback_ws_url(format!("ws://{}/ws", socket.address())),
        )
        .unwrap();
    let sink = Arc::new(Reasons::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while sink.0.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the refusal ends the session");
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.stop();
    let reasons = sink.0.lock().unwrap().clone();
    assert!(reasons[0].contains("INVALID_TOPIC"), "{reasons:?}");
    assert_clean(&format!("{reasons:?}"), "the stream's reasons");
}

/// The text of a refusal is cut short: a credential across the cut must be gone before that.
#[test]
fn a_credential_across_the_cut_of_a_long_reason_does_not_leak_in_part() {
    for status in [200, 400] {
        for before in (100..=300).step_by(10) {
            let message = format!("{}{API_KEY}", "x".repeat(before));
            let body = serde_json::json!({"result": false, "code": "SOMETHING_NEW",
                "message": message})
            .to_string();
            let server = MockServer::start(move |_| Reply::json(status, &body));
            let error = Pionex
                .connect(&credentials(), &env(&server.url))
                .err()
                .expect("connect fails");
            assert!(!shown(&error).contains(&API_KEY[..8]), "{status} {before}");
        }
    }
}
