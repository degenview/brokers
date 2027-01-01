//! No key, secret or signed query may reach anything that leaves the adapter: an error, its
//! detail, its code, a `Debug` print, or a runtime snapshot. The servers here echo everything they
//! were sent, which is the worst a broker (or a proxy) could do.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::Binance;
use super::fake::{API_KEY, SECRET_KEY, credentials};
use super::signer::BinanceSigner;
use crate::adapter::{Broker, Env};
use crate::model::pending::MemoryJournal;
use crate::model::reducer::Notice;
use crate::model::types::{ClientOrderId, OrderDraft, OrderKind, ProductId, Side, TimeInForce};
use crate::runtime::{BrokerRuntime, NoticeSink, RuntimeConfig, Status, Waker};
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

fn assert_clean(text: &str, context: &str) {
    for secret in [API_KEY, SECRET_KEY] {
        assert!(
            !text.contains(secret),
            "{context} leaked a credential: {text}"
        );
    }
}

/// An error body quoting the request back, the key header included.
fn hostile(status: u16, request: &RecordedRequest) -> Reply {
    let echoed = format!(
        "{} {} key={} body={}",
        request.method,
        request.target,
        request.header("x-mbx-apikey").unwrap_or(""),
        request.body
    );
    Reply::json(
        status,
        serde_json::json!({"msg": echoed, "code": echoed}).to_string(),
    )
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

#[test]
fn errors_from_an_echoing_server_carry_no_credential() {
    for status in [400_u16, 401, 403, 404, 418, 429, 500, 502] {
        let server = MockServer::start(move |request| {
            if request.path() == "/api/v3/time" {
                return Reply::json(200, r#"{"serverTime":1700000000000}"#);
            }
            hostile(status, request)
        });
        let env = Env::default()
            .with_loopback_base_url(server.url.clone())
            .with_request_gap(std::time::Duration::from_millis(1));
        let error = Binance
            .connect(&credentials(), &env)
            .err()
            .expect("connect fails");
        let everything = format!("{error} | {} | {:?} | {error:?}", error.detail, error.code);
        assert_clean(&everything, &format!("a {status} on connect"));
    }
}

#[test]
fn a_refused_order_a_failed_read_and_a_refused_preview_carry_no_credential() {
    // Healthy enough to connect, hostile on everything after.
    let account_reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&account_reads);
    let server = MockServer::start(move |request| match request.path() {
        "/api/v3/time" => Reply::json(200, r#"{"serverTime":1700000000000}"#),
        "/sapi/v1/account/apiRestrictions" => Reply::json(
            200,
            r#"{"enableReading":true,"enableSpotAndMarginTrading":true}"#,
        ),
        "/api/v3/account" if counter.fetch_add(1, Ordering::SeqCst) == 0 => {
            Reply::json(200, r#"{"canTrade":true,"uid":9,"balances":[]}"#)
        }
        _ => hostile(400, request),
    });
    let env = Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(std::time::Duration::from_millis(1));
    let connection = Binance.connect(&credentials(), &env).expect("connect");
    for error in [
        connection
            .place(&draft(), &ClientOrderId::new("c"))
            .unwrap_err(),
        connection.balances().unwrap_err(),
        connection.open_orders().unwrap_err(),
    ] {
        let everything = format!("{error} | {} | {:?} | {error:?}", error.detail, error.code);
        assert_clean(&everything, "a hostile 400");
    }
    // A refusal of a preview is shown to the user as a problem.
    let preview = connection
        .preview(&draft())
        .expect("a preview with problems");
    assert!(!preview.problems.is_empty());
    assert_clean(&format!("{preview:?}"), "a refused preview");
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
        if request.path() == "/api/v3/time" {
            return Reply::json(200, r#"{"serverTime":1700000000000}"#);
        }
        hostile(401, request)
    });
    let env = Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(std::time::Duration::from_millis(1));
    let config = RuntimeConfig::new(
        env,
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(&Binance, credentials(), config);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !matches!(runtime.snapshot().status, Status::Failed(_)) {
        assert!(
            std::time::Instant::now() < deadline,
            "the runtime should fail on a 401"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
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
    let signer = BinanceSigner::new(
        API_KEY,
        SECRET_KEY,
        Arc::new(crate::testing::ManualClock::new(0)),
    );
    assert_clean(&format!("{signer:?}"), "BinanceSigner");
}
