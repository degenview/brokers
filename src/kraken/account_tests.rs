//! Connecting, reading the account and the markets, and what the key may do, against the fake
//! exchange (and, where the fake is too well behaved, a scripted server).

use std::sync::Arc;
use std::time::Duration;

use super::fake::{API_KEY, IBAN, KrakenExchange, PRIVATE_KEY, credentials};
use super::{ID, Kraken};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::types::{OrderType, ProductId, Restrictions, TifKind};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, Reply};

fn env(exchange: &KrakenExchange) -> Env {
    Env::default()
        .with_loopback_base_url(exchange.rest.url())
        .with_loopback_ws_url(exchange.stream.url.clone())
        .with_request_gap(Duration::from_millis(1))
}

fn connect(exchange: &KrakenExchange) -> Box<dyn Connection> {
    Kraken
        .connect(&credentials(), &env(exchange))
        .expect("connect")
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn d(text: &str) -> rust_decimal::Decimal {
    text.parse().unwrap()
}

#[test]
fn connecting_measures_the_clock_reads_the_key_and_names_the_account() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let session = connection.session();
    assert_eq!(connection.broker(), ID);
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(!session.permissions.can_transfer);
    assert_eq!(session.accounts[0].id.as_str(), IBAN);

    let seen = exchange.rest.server.requests();
    let paths: Vec<_> = seen.iter().map(|r| r.path()).collect();
    assert_eq!(
        paths,
        [
            "/0/public/Time",
            "/0/private/GetApiKeyInfo",
            "/0/private/BalanceEx"
        ],
        "reads only"
    );
    assert!(seen.iter().all(|r| r.method != "DELETE"));
    // The time is public: no key and no signature leave with it.
    assert!(seen[0].header("api-key").is_none() && seen[0].header("api-sign").is_none());
    // Everything after is a form post: the nonce first, the key and signature in headers.
    for request in &seen[1..] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.header("api-key"), Some(API_KEY));
        assert_eq!(
            request.header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert!(request.header("api-sign").is_some_and(|s| s.len() == 88));
        assert!(request.body.starts_with("nonce="), "{}", request.body);
        assert!(request.query().is_empty(), "nothing rides on the address");
        assert!(!request.body.contains(PRIVATE_KEY) && !request.body.contains(API_KEY));
    }
}

#[test]
fn a_clock_that_is_off_is_corrected_by_what_kraken_says_the_time_is() {
    let exchange = KrakenExchange::start();
    // Kraken's clock is an hour ahead of this computer's: uncorrected, every nonce is far behind.
    exchange.rest.with_state(|s| s.clock_skew_ms = 3_600_000);
    let connection = connect(&exchange);
    connection.balances().expect("balances");
    let expected = now_ms() + 3_600_000;
    let nonces = exchange.rest.with_state(|s| s.nonces_seen.clone());
    assert!(nonces.len() >= 3);
    for nonce in nonces {
        let nonce = i64::try_from(nonce).unwrap();
        // Kraken states its time in whole seconds.
        assert!(
            (nonce - expected).abs() < 3_000,
            "a nonce {} ms from Kraken's time",
            nonce - expected
        );
    }
}

#[test]
fn nonces_only_grow_even_when_threads_ask_together() {
    let exchange = KrakenExchange::start();
    let connection: Arc<dyn Connection> = Arc::from(connect(&exchange));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let connection = Arc::clone(&connection);
            std::thread::spawn(move || {
                for _ in 0..8 {
                    connection.balances().expect("balances");
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    // The fake refuses a nonce that is not above the last one (EAPI:Invalid nonce), so every call
    // above succeeding says they arrived in order; the record says the same.
    let nonces = exchange.rest.with_state(|s| s.nonces_seen.clone());
    assert!(nonces.len() >= 34);
    assert!(nonces.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn a_nonce_kraken_refuses_is_reported_and_a_write_is_known_not_to_have_been_placed() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    // Another program has used the key with larger nonces.
    exchange.rest.with_state(|s| s.last_nonce = u64::MAX / 2);
    let read = connection.balances().unwrap_err();
    assert_eq!(read.kind, ErrorKind::Transient);
    assert!(read.to_string().contains("key of its own"), "{read}");
    let draft = super::orders_tests::limit_draft("0.001", "90000.0");
    let written = connection
        .place(&draft, &crate::model::types::ClientOrderId::new("c-1"))
        .unwrap_err();
    assert_eq!(
        written.kind,
        ErrorKind::Rejected,
        "refused before anything was read"
    );
    assert_eq!(exchange.rest.with_state(|s| s.orders.len()), 0);
}

#[test]
fn missing_credentials_are_reported_without_a_network_call() {
    let exchange = KrakenExchange::start();
    let error = Kraken
        .connect(&Credentials::new(), &env(&exchange))
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let half = Credentials::new().with("api_key", API_KEY);
    assert_eq!(
        Kraken.connect(&half, &env(&exchange)).err().unwrap().kind,
        ErrorKind::Invalid
    );
    // A private key that is not base64 is refused before anything is sent, and not repeated.
    let garbled = credentials().with("private_key", "this is not base64 !!");
    let error = Kraken.connect(&garbled, &env(&exchange)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(!format!("{error} {}", error.detail).contains("this is not base64"));
    assert_eq!(exchange.rest.server.request_count(), 0);
}

#[test]
fn a_wrong_key_or_private_key_is_an_authentication_error_that_echoes_neither() {
    let exchange = KrakenExchange::start();
    // Valid base64, but not this key's.
    let wrong_private = credentials().with("private_key", "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=");
    let error = Kraken
        .connect(&wrong_private, &env(&exchange))
        .err()
        .unwrap();
    assert_eq!(
        error.kind,
        ErrorKind::Auth,
        "a bad signature is a 200 with an error"
    );
    assert_eq!(error.code.as_deref(), Some("EAPI:Invalid signature"));

    let wrong_key = credentials().with("api_key", "not-the-api-key-at-all-either");
    let error = Kraken.connect(&wrong_key, &env(&exchange)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    let shown = format!("{error} {} {:?}", error.detail, error.code);
    assert!(!shown.contains("not-the-api-key"));
}

fn scripted_key(permissions: &str, iban: &str) -> MockServer {
    let body = format!(
        r#"{{"error":[],"result":{{"permissions":{permissions},"iban":"{iban}","nonce":1}}}}"#
    );
    MockServer::start(move |request| match request.path() {
        "/0/public/Time" => Reply::json(200, r#"{"error":[],"result":{"unixtime":1700000000}}"#),
        "/0/private/GetApiKeyInfo" => Reply::json(200, body.clone()),
        "/0/private/BalanceEx" => Reply::json(200, r#"{"error":[],"result":{}}"#),
        _ => Reply::json(404, "{}"),
    })
}

fn connect_to(server: &MockServer) -> crate::error::Result<Box<dyn Connection>> {
    Kraken.connect(
        &credentials(),
        &Env::default()
            .with_loopback_base_url(server.url.clone())
            .with_request_gap(Duration::from_millis(1)),
    )
}

#[test]
fn a_key_that_cannot_read_is_refused_naming_what_to_tick() {
    let server = scripted_key(r#"["query-funds"]"#, "AB12");
    let error = connect_to(&server).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Permission);
    let text = error.to_string();
    assert!(
        text.contains("Query open orders & trades")
            && text.contains("Query closed orders & trades"),
        "{text}"
    );
    assert!(
        !text.contains("Query Funds,"),
        "what it has is not asked for again: {text}"
    );
}

#[test]
fn a_key_that_says_nothing_about_itself_or_its_account_is_not_used() {
    let none = scripted_key("[]", "AB12");
    assert_eq!(connect_to(&none).err().unwrap().kind, ErrorKind::Invalid);
    let anonymous = scripted_key(
        r#"["query-funds","query-open-trades","query-closed-trades"]"#,
        "",
    );
    let error = connect_to(&anonymous).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("which account"), "{error}");
}

#[test]
fn a_key_that_cannot_trade_or_cannot_follow_orders_is_view_only_and_says_why() {
    for granted in [
        // No permission to create orders.
        vec![
            "query-funds",
            "query-open-trades",
            "query-closed-trades",
            "create-ws-token",
        ],
        // Orders could be placed, but not followed live.
        vec![
            "query-funds",
            "query-open-trades",
            "query-closed-trades",
            "modify-trades",
            "close-trades",
        ],
    ] {
        let exchange = KrakenExchange::start();
        exchange.rest.with_state(|s| {
            s.permissions = granted.iter().map(|p| (*p).to_owned()).collect();
        });
        let connection = connect(&exchange);
        assert!(!connection.session().permissions.can_trade, "{granted:?}");
        let spec = connection.products().unwrap().remove(0);
        let capabilities = connection.capabilities(&spec);
        assert!(!capabilities.is_tradable());
        assert!(
            capabilities
                .blocked_reason()
                .is_some_and(|r| r.contains("read but not trade")),
            "{capabilities:?}"
        );
    }
    // Without the WebSocket permission no stream is started, and the user is told why.
    let exchange = KrakenExchange::start();
    exchange
        .rest
        .with_state(|s| s.permissions.retain(|p| p != "create-ws-token"));
    let connection = connect(&exchange);
    let sink = Arc::new(NullSink);
    let Err(error) = connection.open_stream(sink) else {
        panic!("no stream without the permission");
    };
    assert_eq!(error.kind, ErrorKind::Permission);
    assert!(error.to_string().contains("WebSocket"), "{error}");
    assert_eq!(exchange.stream.connections(), 0);
    assert!(exchange.rest.with_state(|s| s.tokens.is_empty()));
}

struct NullSink;
impl crate::model::events::EventSink for NullSink {
    fn event(&self, _: crate::model::events::StreamEvent) {}
}

#[test]
fn a_key_that_could_move_funds_is_marked_so() {
    let exchange = KrakenExchange::start();
    exchange
        .rest
        .with_state(|s| s.permissions.push("withdraw-funds".to_owned()));
    assert!(connect(&exchange).session().permissions.can_transfer);
    let earn = KrakenExchange::start();
    earn.rest
        .with_state(|s| s.permissions.push("earn-funds".to_owned()));
    assert!(connect(&earn).session().permissions.can_transfer);
}

#[test]
fn balances_are_the_spendable_assets_under_their_common_names() {
    let exchange = KrakenExchange::start();
    let balances = connect(&exchange).balances().unwrap();
    let find = |asset: &str| balances.iter().find(|b| b.asset == asset);
    let usd = find("USD").expect("ZUSD is USD");
    assert_eq!((usd.available, usd.held), (d("10000"), d("0")));
    let btc = find("BTC").expect("XXBT is BTC");
    assert_eq!(btc.available, d("0.5"), "the balance less what orders hold");
    assert_eq!(btc.held, d("0.1"));
    assert_eq!(btc.account.as_str(), IBAN);
    // Earning, staked and tokenized variants are not spendable as they are and are not shown.
    assert_eq!(balances.len(), 2, "{balances:?}");
}

#[test]
fn the_market_list_has_this_adapters_markets_with_their_rules_in_common_names() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let products = connection.products().unwrap();
    let ids: Vec<_> = products.iter().map(|p| p.id.as_str().to_owned()).collect();
    assert_eq!(
        ids,
        ["BTC/USD", "ETH/EUR"],
        "a tokenized stock is not offered"
    );
    let btc = &products[0];
    assert_eq!((btc.base.as_str(), btc.quote.as_str()), ("BTC", "USD"));
    assert_eq!(btc.price_increment, d("0.1"));
    assert_eq!(btc.base_increment, d("0.00000001"));
    assert_eq!(btc.base_min, d("0.00005"));
    assert_eq!(btc.quote_min, d("0.5"));

    // One market, asked for by the name it is ordered under; an unknown one is unsupported.
    let one = connection.product(&ProductId::new("ETH/EUR")).unwrap();
    assert_eq!(one.price_increment, d("0.01"));
    let error = connection.product(&ProductId::new("DOGE/USD")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn a_quote_has_both_sides_and_the_last_price() {
    let exchange = KrakenExchange::start();
    let quote = connect(&exchange)
        .quote(&ProductId::new("BTC/USD"))
        .unwrap();
    assert_eq!(quote.bid, Some(d("89999.5")));
    assert_eq!(quote.ask, Some(d("90000.5")));
    assert_eq!(quote.last, Some(d("90000.0")));
    assert!((quote.time_ms - now_ms()).abs() < 5_000);
}

#[test]
fn what_can_be_placed_follows_the_market_and_the_key() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let mut spec = connection.products().unwrap().remove(0);
    let open = connection.capabilities(&spec);
    assert!(open.is_tradable());
    assert_eq!(
        open.order_types,
        [OrderType::Market, OrderType::Limit, OrderType::StopLimit]
    );
    assert_eq!(
        open.tif,
        [
            TifKind::GoodTilCancelled,
            TifKind::ImmediateOrCancel,
            TifKind::FillOrKill
        ],
        "no good-til-date: Kraken's end time is whole seconds"
    );
    assert_eq!(open.stop_limit_tif, [TifKind::GoodTilCancelled]);
    assert!(open.post_only && open.native_edit && !open.atomic_replace);
    assert!(!open.quote_sized_market);

    spec.restrictions = Restrictions {
        limit_only: true,
        ..Restrictions::default()
    };
    assert_eq!(
        connection.capabilities(&spec).order_types,
        [OrderType::Limit]
    );
    for restricted in [
        Restrictions {
            cancel_only: true,
            ..Restrictions::default()
        },
        Restrictions {
            post_only: true,
            ..Restrictions::default()
        },
        Restrictions {
            offline: true,
            ..Restrictions::default()
        },
    ] {
        spec.restrictions = restricted;
        assert!(
            !connection.capabilities(&spec).is_tradable(),
            "{restricted:?}"
        );
    }
}

#[test]
fn the_fee_schedule_is_a_fraction_per_side() {
    let exchange = KrakenExchange::start();
    let summary = connect(&exchange).fee_summary().unwrap();
    assert_eq!(summary.maker_rate, Some(d("0.0025")));
    assert_eq!(summary.taker_rate, Some(d("0.004")));
    assert!(summary.tier.contains("1000.0000 USD"), "{}", summary.tier);
}

#[test]
fn an_answer_with_an_error_is_never_a_success_even_at_http_200() {
    // Connects, then every read is a 200 that carries an error.
    let server = MockServer::start(|request| match request.path() {
        "/0/public/Time" => Reply::json(200, r#"{"error":[],"result":{"unixtime":1700000000}}"#),
        "/0/private/GetApiKeyInfo" => Reply::json(
            200,
            r#"{"error":[],"result":{"permissions":["query-funds","query-open-trades","query-closed-trades"],"iban":"AB12"}}"#,
        ),
        "/0/private/BalanceEx" => {
            static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Reply::json(200, r#"{"error":[],"result":{}}"#)
            } else {
                Reply::json(
                    200,
                    r#"{"error":["EGeneral:Permission denied"],"result":{}}"#,
                )
            }
        }
        "/0/private/OpenOrders" => Reply::json(200, r#"{"error":[],"result":null}"#),
        "/0/private/ClosedOrders" => Reply::json(200, "not json"),
        _ => Reply::json(200, r#"{"error":["EService:Unavailable"]}"#),
    });
    let connection = connect_to(&server).expect("connect");
    assert_eq!(
        connection.balances().unwrap_err().kind,
        ErrorKind::Permission
    );
    // A missing result is not an empty list.
    assert_eq!(
        connection.open_orders().unwrap_err().kind,
        ErrorKind::Invalid
    );
    // A read that hits a fault is worth repeating by the caller.
    assert_eq!(
        connection.products().unwrap_err().kind,
        ErrorKind::Transient
    );
}
