//! No private key and no signature may reach anything that leaves the adapter: an error, its detail
//! or code, a `Debug` print or a request. The server here echoes everything it was sent, which is
//! the worst an exchange could do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::fake::{ACCOUNT, API_WALLET, API_WALLET_KEY, HyperliquidExchange, credentials};
use super::{FIELD_ACCOUNT, FIELD_API_WALLET_KEY, Hyperliquid};
use crate::adapter::{Broker, Env};
use crate::error::BrokerError;
use crate::model::types::{ClientOrderId, OrderId};
use crate::testing::conformance::Exchange;
use crate::testing::mock::{MockServer, Reply};

fn shown(error: &BrokerError) -> String {
    format!("{error} | {} | {:?} | {error:?}", error.detail, error.code)
}

fn assert_clean(text: &str, what: &str) {
    assert!(
        !text
            .to_lowercase()
            .contains(&API_WALLET_KEY[2..].to_lowercase()),
        "{what} leaked the key: {text}"
    );
}

#[test]
fn a_refused_key_is_never_repeated() {
    let exchange = HyperliquidExchange::start();
    let half = &API_WALLET_KEY[..60];
    for (account, key) in [
        (API_WALLET, API_WALLET_KEY),
        (API_WALLET_KEY, API_WALLET_KEY),
        (ACCOUNT, half),
        ("0xno", API_WALLET_KEY),
    ] {
        let credentials = credentials()
            .with(FIELD_ACCOUNT, account)
            .with(FIELD_API_WALLET_KEY, key);
        let error = Hyperliquid
            .connect(&credentials, &exchange.env())
            .err()
            .unwrap();
        assert_clean(&shown(&error), "a refusal");
        assert!(!shown(&error).contains(half), "{}", shown(&error));
    }
}

#[test]
fn no_request_carries_the_key() {
    let exchange = HyperliquidExchange::start();
    let connection = Hyperliquid
        .connect(
            &credentials(),
            &Exchange::env(&exchange, Arc::new(crate::adapter::SystemClock)),
        )
        .unwrap();
    let id = ClientOrderId::new("00000000-0000-4000-8000-000000000001");
    let placed = connection.place(&exchange.draft(), &id).unwrap();
    connection.cancel(&[placed.order_id]).unwrap();
    connection.balances().unwrap();
    let requests = exchange.rest.server.requests();
    assert!(requests.len() > 5);
    for request in requests {
        assert_clean(&format!("{request:?}"), "a request");
    }
}

/// A server that connects us and then answers every action with what it was sent.
#[test]
fn errors_from_an_echoing_server_carry_no_key_and_no_signature() {
    for (status, wrapped) in [
        (200, true),
        (200, false),
        (400, false),
        (403, false),
        (422, false),
        (429, false),
        (500, false),
    ] {
        let signatures: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&signatures);
        let real = HyperliquidExchange::start();
        let inner = real.rest.url().to_owned();
        let server = MockServer::start(move |request| {
            if request.path() == "/info" {
                let mut answer = ureq::post(format!("{inner}/info"))
                    .send(request.body.as_bytes())
                    .expect("the fake answers");
                return Reply::json(200, answer.body_mut().read_to_string().unwrap());
            }
            let body: Value = serde_json::from_str(&request.body).unwrap();
            for part in ["r", "s"] {
                let value = body["signature"][part].as_str().unwrap().to_owned();
                seen.lock().unwrap().push(value);
            }
            let echo = format!("{} {}", request.target, request.body);
            Reply::json(
                status,
                if wrapped {
                    json!({"status": "err", "response": echo}).to_string()
                } else {
                    json!({"message": echo, "code": echo}).to_string()
                },
            )
        });
        let env = Env::default()
            .with_loopback_base_url(server.url.clone())
            .with_request_gap(Duration::from_millis(1));
        let connection = Hyperliquid.connect(&credentials(), &env).unwrap();
        let id = ClientOrderId::new("00000000-0000-4000-8000-000000000001");
        let mut texts = vec![shown(&connection.place(&real.draft(), &id).unwrap_err())];
        // The order exists on the fake, so the cancel gets as far as being sent.
        let order = Hyperliquid
            .connect(
                &credentials(),
                &Exchange::env(&real, Arc::new(crate::adapter::SystemClock)),
            )
            .unwrap()
            .place(&real.draft(), &id)
            .unwrap()
            .order_id;
        texts.push(match connection.cancel(&[OrderId::new(&order.0)]) {
            Ok(results) => format!("{results:?}"),
            Err(error) => shown(&error),
        });
        let signatures = signatures.lock().unwrap();
        assert_eq!(signatures.len(), 4);
        for text in texts {
            assert_clean(&text, "an error");
            for signature in signatures.iter() {
                assert!(!text.contains(signature), "{status} leaked: {text}");
                assert!(!text.contains(&signature[2..]), "{status} leaked: {text}");
            }
        }
    }
}
