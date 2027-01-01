//! The Bitvavo connection against the stateful fake (see `fake.rs`): what each call asks for, what
//! it makes of the answer, and the failures that must not repeat or hide an order.
//!
//! The fake's shapes are constructed from the documentation, not observed with a key.

use std::sync::Arc;
use std::time::Duration;

use rust_decimal::Decimal;
use serde_json::Value;

use super::fake::{
    API_KEY, BitvavoExchange, FakeTrade, HALTED_MARKET, MARKET, OTHER_MARKET, PRICE, account_id,
    credentials,
};
use crate::adapter::{Clock, Connection, SystemClock};
use crate::error::ErrorKind;
use crate::model::capabilities::Tradability;
use crate::model::orders::{CancelOutcome, EditOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType, ProductId,
    Side, StopDirection, TimeInForce,
};
use crate::testing::conformance::Exchange;

const DAY_MS: i64 = 86_400_000;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &BitvavoExchange) -> Box<dyn Connection> {
    exchange
        .broker()
        .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
        .expect("connects")
}

fn limit(market: &str, side: Side, size: &str, price: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(market),
        side,
        kind: OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

/// A client id Bitvavo takes: a UUID.
fn client(n: u32) -> ClientOrderId {
    ClientOrderId::new(format!("5c0e8a4e-1111-4222-8333-{n:012}"))
}

fn place(connection: &dyn Connection, draft: &OrderDraft, n: u32) -> OrderId {
    connection
        .place(draft, &client(n))
        .expect("placed")
        .order_id
}

fn raw(id: &OrderId) -> String {
    id.as_str()
        .split_once(':')
        .expect("compound id")
        .1
        .to_owned()
}

fn requests(exchange: &BitvavoExchange) -> Vec<String> {
    exchange.rest.with_state(|s| s.requests_seen.clone())
}

fn count(exchange: &BitvavoExchange, what: &str) -> usize {
    requests(exchange).iter().filter(|r| *r == what).count()
}

/// A computer whose clock is an hour ahead of Bitvavo's.
struct Skewed(i64);

impl Clock for Skewed {
    fn now_ms(&self) -> i64 {
        SystemClock.now_ms() + self.0
    }
}

#[test]
fn connecting_names_the_account_by_the_key_and_says_what_the_key_may_do() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let session = connection.session();
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(
        !session.permissions.can_transfer,
        "this crate never withdraws"
    );
    assert_eq!(session.accounts.len(), 1);
    assert_eq!(session.accounts[0].id.as_str(), account_id());
    assert!(!session.accounts[0].id.as_str().contains(API_KEY));
    // The same key is always the same account.
    let again = connect(&exchange);
    assert_eq!(again.session().accounts[0].id, session.accounts[0].id);
}

#[test]
fn public_reads_carry_no_key_and_private_ones_are_signed_and_the_clock_is_corrected() {
    let exchange = BitvavoExchange::start();
    exchange.rest.with_state(|s| s.enforce_window = true);
    // This computer is an hour ahead: the time Bitvavo reports is what requests are stamped with.
    let connection = exchange
        .broker()
        .connect(&credentials(), &exchange.env(Arc::new(Skewed(3_600_000))))
        .expect("connects despite the skew");
    connection.balances().expect("a signed read");
    connection.products().expect("a public read");
    connection
        .quote(&ProductId::new(MARKET))
        .expect("a public read");
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", PRICE),
        1,
    );
    connection.order(&id).expect("a signed read");
    exchange.rest.with_state(|s| {
        assert_eq!(
            s.keyed_public_requests, 0,
            "market data is asked for without the key"
        );
        assert_eq!(
            s.refused_signatures, 0,
            "every private request was authentic"
        );
    });
}

/// A clock that can be stepped, as a computer's is by time sync or by waking from sleep.
struct Steppable(std::sync::atomic::AtomicI64);

impl Clock for Steppable {
    fn now_ms(&self) -> i64 {
        SystemClock.now_ms() + self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[test]
fn a_clock_stepped_after_connecting_is_measured_again_before_a_request_is_refused() {
    let exchange = BitvavoExchange::start();
    exchange.rest.with_state(|s| s.enforce_window = true);
    let clock = Arc::new(Steppable(std::sync::atomic::AtomicI64::new(0)));
    let connection = exchange
        .broker()
        .connect(&credentials(), &exchange.env(clock.clone()))
        .expect("connects");
    connection.balances().expect("in step");
    // The computer's clock is stepped six minutes (a time sync, a wake from sleep). The offset
    // measured at connect is now wrong by that much, and older than the time it is trusted for.
    // Without measuring again every request would be stamped six minutes off and refused, and a
    // refusal of a read used to end the session.
    clock
        .0
        .store(6 * 60_000, std::sync::atomic::Ordering::SeqCst);
    connection.balances().expect("measured again, then sent");
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    connection.order(&id).expect("still in step");
    exchange.rest.with_state(|s| {
        assert_eq!(
            s.refused_signatures, 0,
            "no request went out stamped wrongly"
        );
    });
    assert!(
        count(&exchange, "GET /v2/time") >= 2,
        "the clock was read again"
    );
}

#[test]
fn a_read_refused_for_its_time_measures_the_clock_and_is_asked_once_more() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let before = count(&exchange, "GET /v2/balance");
    exchange.rest.with_state(|s| s.late_next = 1);
    connection
        .balances()
        .expect("the second ask, stamped afresh, is answered");
    assert_eq!(count(&exchange, "GET /v2/balance"), before + 2);
    // Twice in a row: what Bitvavo says is about the time, never about the key, so the session
    // is not ended (an authentication error ends it: the credentials are dropped and the broker
    // stops).
    exchange.rest.with_state(|s| s.late_next = 2);
    let error = connection.balances().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transient, "{error:?}");
    assert_eq!(error.code.as_deref(), Some("304"));
    assert!(error.to_string().contains("clock"), "{error}");
    connection
        .balances()
        .expect("and the next read is answered");
}

#[test]
fn a_write_refused_for_its_time_is_not_sent_again_and_is_a_refusal_not_a_bad_key() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", "49950");
    let posts = count(&exchange, "POST /v2/order");
    let clock_reads = count(&exchange, "GET /v2/time");
    exchange.rest.with_state(|s| s.late_next = 1);
    let error = connection.place(&draft, &client(1)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected, "{error:?}");
    assert_eq!(
        count(&exchange, "GET /v2/time"),
        clock_reads + 1,
        "the clock was measured again for the next request"
    );
    assert!(error.to_string().contains("clock"), "{error}");
    assert_eq!(count(&exchange, "POST /v2/order"), posts + 1, "sent once");
    assert!(
        exchange.rest.with_state(|s| s.order_bodies.is_empty()),
        "Bitvavo did nothing"
    );
    // The clock was measured again, so trying once more works.
    connection.place(&draft, &client(1)).expect("placed");
}

#[test]
fn a_rate_limit_without_the_header_is_waited_out_until_its_text_says() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| {
        s.rate_limit_next = 1;
        s.rate_limit_reset_in_ms = 25_000;
        s.rate_limit_time_in_text_only = true;
    });
    let before = count(&exchange, "GET /v2/balance");
    let error = connection.balances().unwrap_err();
    let ErrorKind::RateLimited {
        retry_after_ms: Some(wait),
    } = error.kind
    else {
        panic!("{error:?}");
    };
    // About 25 s: the time in the text, not the minute that is used when nothing says.
    assert!((20_000..=26_000).contains(&wait), "{wait}");
    assert_eq!(
        count(&exchange, "GET /v2/balance"),
        before + 1,
        "no repeat into the block"
    );
}

#[test]
fn a_rate_limit_is_waited_out_until_bitvavo_says_and_not_asked_into() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    // Bitvavo names the time its counter resets: a minute from now.
    exchange.rest.with_state(|s| {
        s.rate_limit_next = 1;
        s.rate_limit_reset_in_ms = 45_000;
    });
    let before = count(&exchange, "GET /v2/balance");
    let error = connection.balances().unwrap_err();
    let ErrorKind::RateLimited {
        retry_after_ms: Some(wait),
    } = error.kind
    else {
        panic!("{error:?}");
    };
    // The wait is until the reset time (about 45 s), not a fixed minute and not 5 s.
    assert!((40_000..=46_000).contains(&wait), "{wait}");
    assert_eq!(
        count(&exchange, "GET /v2/balance"),
        before + 1,
        "no repeat into the block"
    );
    // A short block is waited out by the read itself.
    exchange.rest.with_state(|s| {
        s.rate_limit_next = 1;
        s.rate_limit_reset_in_ms = 300;
    });
    connection.balances().expect("asked again after the reset");
}

#[test]
fn a_key_is_refused_when_it_cannot_view_and_trade() {
    let exchange = BitvavoExchange::start();
    exchange.rest.with_state(|s| s.view_only = true);
    let error = exchange
        .broker()
        .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
        .err()
        .expect("refused");
    assert_eq!(error.kind, ErrorKind::Permission, "{error:?}");
    assert!(
        error.to_string().to_lowercase().contains("trade"),
        "{error}"
    );

    let exchange = BitvavoExchange::start();
    exchange.rest.with_state(|s| s.revoked = true);
    let error = exchange
        .broker()
        .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
        .err()
        .expect("refused");
    assert_eq!(error.kind, ErrorKind::Auth, "{error:?}");
    // Nothing of the key is in the sentence.
    assert!(!format!("{error:?}").contains(API_KEY));
}

#[test]
fn an_incomplete_key_is_refused_before_anything_is_sent() {
    let exchange = BitvavoExchange::start();
    let error = exchange
        .broker()
        .connect(
            &crate::secret::Credentials::new().with(super::FIELD_API_KEY, API_KEY),
            &exchange.env(Arc::new(SystemClock)),
        )
        .err()
        .expect("refused");
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(requests(&exchange).is_empty());
}

#[test]
fn balances_are_what_is_free_and_what_is_in_orders_and_empty_ones_are_left_out() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let balances = connection.balances().unwrap();
    let assets: Vec<&str> = balances.iter().map(|b| b.asset.as_str()).collect();
    assert_eq!(assets, ["EUR", "BTC"], "DOGE holds nothing");
    let btc = &balances[1];
    assert_eq!((btc.available, btc.held), (d("1.5"), d("0.25")));
    assert!(balances.iter().all(|b| b.account.as_str() == account_id()));
}

#[test]
fn markets_carry_their_own_increments_limits_and_state() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let products = connection.products().unwrap();
    assert_eq!(products.len(), 3);
    let btc = connection.product(&ProductId::new(MARKET)).unwrap();
    assert_eq!(
        btc.price_increment,
        d("1.00"),
        "Bitvavo's tick is the price step"
    );
    assert_eq!(btc.base_increment, d("0.00000001"));
    assert_eq!(btc.quote_increment, d("0.01"));
    assert_eq!(btc.base_min, d("0.00012497"));
    assert_eq!(btc.quote_min, d("5.00"));
    assert_eq!(btc.base, "BTC");
    assert_eq!(btc.quote, "EUR");
    assert!(btc.restrictions.blocked_reason().is_none());
    let eth = connection.product(&ProductId::new(OTHER_MARKET)).unwrap();
    assert_eq!(eth.price_increment, d("0.01"));

    let halted = connection.product(&ProductId::new(HALTED_MARKET)).unwrap();
    assert!(halted.restrictions.blocked_reason().is_some());
    let caps = connection.capabilities(&halted);
    assert!(matches!(caps.tradable, Tradability::No(_)));

    let caps = connection.capabilities(&btc);
    assert_eq!(caps.tradable, Tradability::Yes);
    for kind in [OrderType::Market, OrderType::Limit, OrderType::StopLimit] {
        assert!(caps.order_types.contains(&kind), "{kind:?}");
    }
    assert!(caps.native_edit && !caps.atomic_replace && !caps.brackets);
    assert!(caps.post_only && caps.quote_sized_market);
    assert_eq!(
        caps.stop_limit_tif.len(),
        1,
        "a stop-limit lasts until cancelled"
    );

    // A market Bitvavo does not list, and one written another way, are not offered.
    for bad in ["NOPE-EUR", "btc-eur", "BTCEUR"] {
        let error = connection.product(&ProductId::new(bad)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{bad}");
    }
}

#[test]
fn a_quote_is_the_best_bid_and_ask_and_the_last_price() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let quote = connection.quote(&ProductId::new(MARKET)).unwrap();
    assert_eq!(quote.bid, Some(d("49999")));
    assert_eq!(quote.ask, Some(d("50001")));
    assert_eq!(quote.last, Some(d(PRICE)));
    assert_eq!(
        connection
            .quote(&ProductId::new("NOPE-EUR"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    let fees = connection.fee_summary().unwrap();
    assert_eq!(fees.maker_rate, Some(d("0.0015")));
    assert_eq!(fees.taker_rate, Some(d("0.0025")));
}

#[test]
fn a_limit_order_is_sent_with_exactly_the_confirmed_terms_and_read_back() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", "49950");
    let id = place(connection.as_ref(), &draft, 1);
    assert_eq!(id.as_str(), format!("{MARKET}:{}", raw(&id)));

    let body: Value = exchange.rest.with_state(|s| s.order_bodies[0].clone());
    assert_eq!(body["market"], MARKET);
    assert_eq!(body["side"], "buy");
    assert_eq!(body["orderType"], "limit");
    assert_eq!(body["amount"], "0.001");
    assert_eq!(body["price"], "49950");
    assert_eq!(body["timeInForce"], "GTC");
    assert_eq!(body["clientOrderId"], client(1).as_str());
    assert_eq!(body["operatorId"], 1);
    assert_eq!(
        body["selfTradePrevention"], "cancelNewest",
        "an order that was not touched is never the one shrunk"
    );
    assert!(body.get("postOnly").is_none());

    let order = connection.order(&id).unwrap();
    assert_eq!(order.id, id);
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.side, Side::Buy);
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.limit_price, Some(d("49950")));
    assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
    assert_eq!(order.client_id, Some(client(1)));
    assert_eq!(order.filled_size, Decimal::ZERO);
    assert!(order.created_ms.is_some());

    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, id);
    // The list of open orders for the whole account is one request.
    assert_eq!(
        count(&exchange, "GET /v2/ordersOpen"),
        2,
        "the probe and the list"
    );
}

#[test]
fn post_only_and_immediate_orders_say_so_and_what_cannot_be_said_is_refused_unsent() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let mut draft = limit(MARKET, Side::Buy, "0.001", "49950");
    if let OrderKind::Limit { post_only, .. } = &mut draft.kind {
        *post_only = true;
    }
    place(connection.as_ref(), &draft, 1);
    assert_eq!(
        exchange
            .rest
            .with_state(|s| s.order_bodies[0]["postOnly"].clone()),
        true
    );

    let mut ioc = limit(MARKET, Side::Buy, "0.001", "49950");
    if let OrderKind::Limit { tif, .. } = &mut ioc.kind {
        *tif = TimeInForce::ImmediateOrCancel;
    }
    place(connection.as_ref(), &ioc, 2);
    assert_eq!(
        exchange
            .rest
            .with_state(|s| s.order_bodies[1]["timeInForce"].clone()),
        "IOC"
    );

    for (tif, post_only) in [
        (TimeInForce::Day, false),
        (TimeInForce::GoodTilDate(1), false),
        (TimeInForce::ImmediateOrCancel, true),
    ] {
        let mut draft = limit(MARKET, Side::Buy, "0.001", "49950");
        if let OrderKind::Limit {
            tif: t,
            post_only: p,
            ..
        } = &mut draft.kind
        {
            *t = tif;
            *p = post_only;
        }
        let error = connection.place(&draft, &client(9)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{tif:?}");
    }
    assert_eq!(
        count(&exchange, "POST /v2/order"),
        2,
        "the refused ones were never sent"
    );
}

#[test]
fn a_stop_limit_order_is_a_stop_loss_or_a_take_profit_by_its_side_and_direction() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let stop = |side, direction| OrderDraft {
        product: ProductId::new(MARKET),
        side,
        kind: OrderKind::StopLimit {
            base_size: d("0.001"),
            stop_price: d("49000"),
            limit_price: d("48990"),
            direction,
            tif: TimeInForce::GoodTilCancelled,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let sell_loss = place(
        connection.as_ref(),
        &stop(Side::Sell, StopDirection::Down),
        1,
    );
    place(connection.as_ref(), &stop(Side::Sell, StopDirection::Up), 2);
    let kinds: Vec<String> = exchange.rest.with_state(|s| {
        s.order_bodies
            .iter()
            .map(|b| b["orderType"].as_str().unwrap().to_owned())
            .collect()
    });
    assert_eq!(kinds, ["stopLossLimit", "takeProfitLimit"]);
    let body = exchange.rest.with_state(|s| s.order_bodies[0].clone());
    assert_eq!(body["triggerAmount"], "49000");
    assert_eq!(body["price"], "48990");
    assert_eq!(body["triggerType"], "price");
    let order = connection.order(&sell_loss).unwrap();
    assert_eq!(order.order_type, OrderType::StopLimit);
    assert_eq!(order.stop_price, Some(d("49000")));
    assert_eq!(order.stop_direction, Some(StopDirection::Down));
    assert_eq!(
        order.status,
        OrderStatus::Open,
        "waiting for its trigger is working"
    );
    assert!(!order.stop_triggered);
}

#[test]
fn a_market_order_in_money_is_sent_as_an_amount_to_spend_and_fills() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d("100")),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let id = place(connection.as_ref(), &draft, 1);
    let body = exchange.rest.with_state(|s| s.order_bodies[0].clone());
    assert_eq!(body["orderType"], "market");
    assert_eq!(body["amountQuote"], "100");
    assert!(body.get("amount").is_none() && body.get("price").is_none());
    let order = connection.order(&id).unwrap();
    assert_eq!(order.status, OrderStatus::Filled);
    assert!(order.filled_size > Decimal::ZERO);
    assert!(connection.open_orders().unwrap().is_empty());
    let fills = connection
        .fills(
            &FillFilter {
                order: Some(id.clone()),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(fills.items.len(), 1);
    assert_eq!(fills.items[0].order_id, id);
    assert_eq!(fills.items[0].side, Side::Buy);
    assert_eq!(fills.items[0].price, d("50001.00"));
}

#[test]
fn what_bitvavo_refuses_is_a_refusal_and_what_may_have_happened_is_never_repeated() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", PRICE);

    // An id Bitvavo would not take is refused here.
    let error = connection
        .place(&draft, &ClientOrderId::new("not-a-uuid"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(count(&exchange, "POST /v2/order"), 0);

    // A refusal of the order is one, with the reason in words.
    exchange.rest.with_state(|s| s.refuse_create = true);
    let error = connection.place(&draft, &client(1)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected, "{error:?}");
    assert!(
        error.to_string().to_lowercase().contains("balance"),
        "{error}"
    );
    assert_eq!(count(&exchange, "POST /v2/order"), 1);

    // An id used before may be this very order: it is looked up, not called a refusal.
    let id = place(connection.as_ref(), &draft, 2);
    let error = connection.place(&draft, &client(2)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{error:?}");
    assert_eq!(error.code.as_deref(), Some("220"));
    let found = connection.find_by_client_id(&client(2), 0).unwrap();
    assert_eq!(found.map(|o| o.id), Some(id));

    // A market that is not trading, a price off the tick.
    let halted = limit(HALTED_MARKET, Side::Buy, "10", "1.0000");
    assert_eq!(
        connection.place(&halted, &client(3)).unwrap_err().kind,
        ErrorKind::Rejected
    );
    let off = limit(MARKET, Side::Buy, "0.001", "50000.5");
    assert_eq!(
        connection.place(&off, &client(4)).unwrap_err().kind,
        ErrorKind::Rejected
    );

    // A server fault after the order was made: unknown, sent once.
    let posts = count(&exchange, "POST /v2/order");
    exchange
        .rest
        .with_state(|s| s.status_after_create = Some(503));
    let error = connection.place(&draft, &client(5)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{error:?}");
    assert_eq!(count(&exchange, "POST /v2/order"), posts + 1);
    let found = connection.find_by_client_id(&client(5), 0).unwrap();
    assert!(found.is_some(), "the order the fault hid is found");

    // A lost reply: unknown, sent once, found.
    let posts = count(&exchange, "POST /v2/order");
    exchange
        .rest
        .with_state(|s| s.drop_reply_after_create = true);
    let error = connection.place(&draft, &client(6)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{error:?}");
    assert_eq!(count(&exchange, "POST /v2/order"), posts + 1);

    // A rate limit on a write is reported and not tried again.
    let posts = count(&exchange, "POST /v2/order");
    exchange.rest.with_state(|s| s.rate_limit_next = 1);
    let error = connection.place(&draft, &client(7)).unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::RateLimited { .. }),
        "{error:?}"
    );
    // The fake answered before it saw the request, so nothing was made.
    assert_eq!(count(&exchange, "POST /v2/order"), posts + 1);
    assert!(
        connection
            .find_by_client_id(&client(7), 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_cancel_is_a_request_and_what_the_order_became_is_read_when_it_cannot_be_cancelled() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", "49950");

    let id = place(connection.as_ref(), &draft, 1);
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    let query = exchange.rest.with_state(|s| s.cancel_queries[0].clone());
    assert!(query.contains(&format!("market={MARKET}")), "{query}");
    assert!(query.contains(&format!("orderId={}", raw(&id))), "{query}");
    assert!(query.contains("operatorId=1"), "{query}");

    // Already cancelled: gone.
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::NotFound);

    // Filled before the cancel arrived: said so.
    let filled = place(connection.as_ref(), &draft, 2);
    exchange.rest.set_order(&raw(&filled), "FILLED", "0.001");
    let results = connection.cancel(std::slice::from_ref(&filled)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);

    // Not an order Bitvavo listed: refused unsent.
    let before = requests(&exchange).len();
    let results = connection
        .cancel(&[OrderId::new("nonsense"), OrderId::new("BTC-EUR:nope")])
        .unwrap();
    assert!(
        results
            .iter()
            .all(|r| matches!(r.outcome, CancelOutcome::Rejected(_)))
    );
    assert_eq!(requests(&exchange).len(), before, "nothing was sent");

    // An order of another market is cancelled in its own.
    let eth = place(
        connection.as_ref(),
        &limit(OTHER_MARKET, Side::Sell, "1", "3100.00"),
        3,
    );
    let results = connection.cancel(std::slice::from_ref(&eth)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    let query = exchange
        .rest
        .with_state(|s| s.cancel_queries.last().cloned().unwrap());
    assert!(query.contains(&format!("market={OTHER_MARKET}")), "{query}");
}

#[test]
fn an_order_that_is_not_active_is_found_gone_by_code_233_as_by_240() {
    let exchange = BitvavoExchange::start();
    exchange.rest.with_state(|s| s.not_active_is_233 = true);
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", "49950");

    // Cancelled, then cancelled again: gone, and what became of it is read, as for 240.
    let id = place(connection.as_ref(), &draft, 1);
    connection.cancel(std::slice::from_ref(&id)).unwrap();
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::NotFound);

    // Filled before the cancel arrived: said so, not "refused".
    let filled = place(connection.as_ref(), &draft, 2);
    exchange.rest.set_order(&raw(&filled), "FILLED", "0.001");
    let results = connection.cancel(std::slice::from_ref(&filled)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);

    // An edit of an order that has finished is "no such open order", not a refusal of the change.
    let open = place(connection.as_ref(), &draft, 3);
    let order = connection.order(&open).unwrap();
    exchange.rest.set_order(&raw(&open), "FILLED", "0.001");
    let error = connection
        .amend(
            &order,
            &OrderChange {
                price: Some(d("49960")),
                ..OrderChange::default()
            },
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound, "{error:?}");
}

#[test]
fn a_write_that_fails_in_the_middle_of_a_cancel_is_unknown_not_rejected() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    exchange
        .rest
        .with_state(|s| s.status_for_next_write = Some(503));
    match connection.cancel(std::slice::from_ref(&id)) {
        Ok(results) => assert!(
            matches!(results[0].outcome, CancelOutcome::Unknown(_)),
            "{:?}",
            results[0]
        ),
        Err(error) => assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{error:?}"),
    }
    assert_eq!(count(&exchange, "DELETE /v2/order"), 1, "never repeated");
}

#[test]
fn an_edit_changes_the_order_in_place_and_sends_only_what_differs() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    let order = connection.order(&id).unwrap();

    let preview = connection
        .preview_edit(
            &order,
            &OrderChange {
                price: Some(d("50000.5")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    assert!(
        !preview.is_acceptable(),
        "a price off the tick is a problem"
    );
    let good = connection
        .preview_edit(
            &order,
            &OrderChange {
                price: Some(d("49960")),
                size: Some(d("0.002")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    assert!(good.is_acceptable(), "{:?}", good.problems);
    assert_eq!(good.base_size, Some(d("0.002")));
    assert_eq!(good.quote_size, Some(d("99.92")));

    let outcome = connection
        .amend(
            &order,
            &OrderChange {
                price: Some(d("49960")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    assert_eq!(outcome, EditOutcome::Native);
    let body = exchange.rest.with_state(|s| s.update_bodies[0].clone());
    assert_eq!(body["market"], MARKET);
    assert_eq!(body["orderId"], raw(&id));
    assert_eq!(body["price"], "49960");
    assert_eq!(body["operatorId"], 1);
    assert!(
        body.get("amount").is_none(),
        "the size did not change: {body}"
    );
    let read = connection.order(&id).unwrap();
    assert_eq!(read.limit_price, Some(d("49960")));
    assert_eq!(read.id, id, "the order keeps its id");

    // A new total size is the whole size, not the difference.
    connection
        .amend(
            &read,
            &OrderChange {
                size: Some(d("0.003")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    let body = exchange.rest.with_state(|s| s.update_bodies[1].clone());
    assert_eq!(body["amount"], "0.003");
    assert!(body.get("price").is_none());

    // Nothing to change, and an order that cannot be changed, are refused unsent.
    let sent = count(&exchange, "PUT /v2/order");
    let current = connection.order(&id).unwrap();
    assert_eq!(
        connection
            .amend(&current, &OrderChange::default())
            .unwrap_err()
            .kind,
        ErrorKind::Invalid
    );
    let same = OrderChange {
        price: current.limit_price,
        ..OrderChange::default()
    };
    assert_eq!(
        connection.amend(&current, &same).unwrap_err().kind,
        ErrorKind::Invalid
    );
    exchange.rest.set_order(&raw(&id), "FILLED", "0.003");
    let done = connection.order(&id).unwrap();
    let change = OrderChange {
        price: Some(d("49970")),
        ..OrderChange::default()
    };
    assert_eq!(
        connection.amend(&done, &change).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(count(&exchange, "PUT /v2/order"), sent);
}

#[test]
fn an_edit_that_answers_with_another_order_is_followed_and_a_stop_is_edited_by_its_trigger() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    let order = connection.order(&id).unwrap();
    exchange.rest.with_state(|s| s.new_id_on_update = true);
    let outcome = connection
        .amend(
            &order,
            &OrderChange {
                price: Some(d("49960")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    let EditOutcome::ReplacedAtomically(new_id) = outcome else {
        panic!("{outcome:?}");
    };
    assert_ne!(new_id, id);
    assert!(new_id.as_str().starts_with("BTC-EUR:"));

    exchange.rest.with_state(|s| s.new_id_on_update = false);
    let stop = place(
        connection.as_ref(),
        &OrderDraft {
            product: ProductId::new(MARKET),
            side: Side::Sell,
            kind: OrderKind::StopLimit {
                base_size: d("0.001"),
                stop_price: d("49000"),
                limit_price: d("48990"),
                direction: StopDirection::Down,
                tif: TimeInForce::GoodTilCancelled,
            },
            approved: Default::default(),
            reduce_only: false,
        },
        2,
    );
    let order = connection.order(&stop).unwrap();
    connection
        .amend(
            &order,
            &OrderChange {
                stop_price: Some(d("49100")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    let body = exchange
        .rest
        .with_state(|s| s.update_bodies.last().cloned().unwrap());
    assert_eq!(body["triggerAmount"], "49100");
    assert!(body.get("price").is_none());
    // A limit order has no stop to change.
    let limit_order = connection.order(&id).unwrap();
    let error = connection
        .amend(
            &limit_order,
            &OrderChange {
                stop_price: Some(d("49100")),
                ..OrderChange::default()
            },
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
}

#[test]
fn an_order_is_found_by_its_client_id_among_the_open_and_the_finished_and_not_found_only_when_every_list_was_read()
 {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", "49950");
    let open = place(connection.as_ref(), &draft, 1);
    let finished = place(connection.as_ref(), &draft, 2);
    exchange.rest.set_order(&raw(&finished), "FILLED", "0.001");
    let market = ProductId::new(MARKET);
    let found = connection
        .find_by_client_id(&client(1), 0)
        .unwrap()
        .expect("the open one");
    assert_eq!(found.id, open);
    assert_eq!(
        connection
            .find_submission(&client(2), &market, 0)
            .unwrap()
            .map(|o| o.id),
        Some(finished.clone())
    );
    assert!(
        connection
            .find_by_client_id(&client(3), 0)
            .unwrap()
            .is_none()
    );
    assert!(
        connection
            .find_submission(&client(3), &market, 0)
            .unwrap()
            .is_none()
    );
    // A client id that is not a UUID was never sent, so nothing is looked for.
    let sent = requests(&exchange).len();
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("x"), 0)
            .unwrap()
            .is_none()
    );
    assert_eq!(requests(&exchange).len(), sent);

    // A list that cannot be read leaves the answer open: never "not found".
    exchange.rest.with_state(|s| s.revoked = true);
    assert!(connection.find_by_client_id(&client(3), 0).is_err());
    assert!(connection.find_submission(&client(3), &market, 0).is_err());
}

#[test]
fn history_is_read_newest_first_a_market_at_a_time_and_pages_walk_back_in_time() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", "49950");
    let mut ids = Vec::new();
    for n in 1..=5 {
        ids.push(place(connection.as_ref(), &draft, n));
        std::thread::sleep(Duration::from_millis(3));
    }
    exchange.rest.set_order(&raw(&ids[0]), "FILLED", "0.001");
    exchange.rest.set_order(&raw(&ids[1]), "CANCELLED", "0");
    let filter = HistoryFilter {
        product: Some(ProductId::new(MARKET)),
        limit: 2,
        ..HistoryFilter::default()
    };
    let mut seen: Vec<OrderId> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let page = connection
            .order_history(&filter, cursor.as_deref())
            .unwrap();
        assert!(page.items.len() <= 2);
        seen.extend(page.items.iter().map(|o| o.id.clone()));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let mut expected: Vec<OrderId> = ids.iter().rev().cloned().collect();
    assert_eq!(seen, expected, "every order once, newest first");
    expected.sort();
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique, expected);

    // By status: the finished ones only.
    let page = connection
        .order_history(
            &HistoryFilter {
                statuses: vec![OrderStatus::Filled, OrderStatus::Cancelled],
                product: Some(ProductId::new(MARKET)),
                limit: 50,
                ..HistoryFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(page.next_cursor.is_none());

    // Without a market, the markets this account has been seen in are read.
    let page = connection
        .order_history(
            &HistoryFilter {
                limit: 50,
                ..HistoryFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(page.items.len(), 5);
}

#[test]
fn fills_are_read_a_day_at_a_time_on_the_side_of_the_order_and_walk_back() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", PRICE),
        1,
    );
    exchange.rest.set_order(&raw(&id), "OPEN", "0.0004");
    exchange.rest.set_order(&raw(&id), "FILLED", "0.001");
    let now = SystemClock.now_ms();
    // A trade of three days ago, of an order this connection never saw.
    exchange.rest.with_state(|s| {
        s.trades.push(FakeTrade {
            id: "old-trade".to_owned(),
            order_id: "00000000-0000-4000-8000-0000000000aa".to_owned(),
            market: MARKET.to_owned(),
            side: "sell".to_owned(),
            amount: "0.5".to_owned(),
            price: "40000".to_owned(),
            time_ms: now - 3 * DAY_MS,
        });
    });
    let filter = FillFilter {
        product: Some(ProductId::new(MARKET)),
        limit: 100,
        ..FillFilter::default()
    };
    let mut fills = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = connection.fills(&filter, cursor.as_deref()).unwrap();
        pages += 1;
        fills.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() || pages > 12 {
            break;
        }
    }
    assert!(cursor.is_none(), "the walk ends at the floor");
    assert_eq!(pages, 8, "a week, a little under a day at a time");
    assert_eq!(fills.len(), 3);
    assert!(
        exchange.rest.with_state(|s| s.widest_trade_window_ms) < DAY_MS,
        "no request asked for a day or more"
    );
    assert!(
        fills.windows(2).all(|w| w[0].time_ms >= w[1].time_ms),
        "newest first"
    );
    // The fills of our order are on our side; the old one's order is unknown, so the trade's own
    // side is used (the taker's).
    assert!(
        fills
            .iter()
            .take(2)
            .all(|f| f.side == Side::Buy && f.order_id == id)
    );
    assert_eq!(fills[2].id, "old-trade");
    assert_eq!(fills[2].side, Side::Sell);
    assert_eq!(fills[0].size + fills[1].size, d("0.001"));
    assert!(fills.iter().all(|f| f.fee >= Decimal::ZERO));
}

#[test]
fn the_fills_of_one_order_are_found_by_a_connection_that_never_saw_it() {
    let exchange = BitvavoExchange::start();
    let first = connect(&exchange);
    let id = place(
        first.as_ref(),
        &limit(MARKET, Side::Sell, "0.001", PRICE),
        1,
    );
    exchange.rest.set_order(&raw(&id), "FILLED", "0.001");
    // A new connection has no memory of the order: its side is read from the order.
    let second = connect(&exchange);
    let before = count(&exchange, "GET /v2/order");
    let page = second
        .fills(
            &FillFilter {
                order: Some(id.clone()),
                limit: 50,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].side, Side::Sell);
    assert!(count(&exchange, "GET /v2/order") > before);
    // Only that order's market was asked, and the order is not listed under another's name.
    let trades = count(&exchange, "GET /v2/trades");
    assert_eq!(trades, 1);
    let none = second
        .fills(
            &FillFilter {
                order: Some(OrderId::new("nonsense")),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert!(none.items.is_empty() && none.next_cursor.is_none());
}

#[test]
fn a_preview_is_worked_out_from_the_book_and_the_fee_rates_and_checked_against_the_balance() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let preview = connection
        .preview(&limit(MARKET, Side::Buy, "0.001", "50000"))
        .unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.quote_size, Some(d("50")));
    assert_eq!(preview.fees, Some(d("0.075")), "it rests: the maker rate");
    assert_eq!(preview.order_total, Some(d("50.075")));
    assert_eq!(preview.best_bid, Some(d("49999")));
    assert_eq!(preview.best_ask, Some(d("50001")));
    assert!(!preview.warnings.is_empty());

    // Crossing the book takes: the taker rate.
    let taking = connection
        .preview(&limit(MARKET, Side::Buy, "0.001", "50010"))
        .unwrap();
    assert_eq!(taking.fees, Some(d("0.125025")));

    // More than the account holds.
    let too_much = connection
        .preview(&limit(MARKET, Side::Buy, "1", "50000"))
        .unwrap();
    assert!(!too_much.is_acceptable());
    assert_eq!(
        too_much.problems[0].code.as_deref(),
        Some("INSUFFICIENT_BALANCE")
    );
    let sell_too_much = connection
        .preview(&limit(MARKET, Side::Sell, "2", "50000"))
        .unwrap();
    assert!(!sell_too_much.is_acceptable());
    let sell = connection
        .preview(&limit(MARKET, Side::Sell, "1", "50000"))
        .unwrap();
    assert!(sell.is_acceptable(), "{:?}", sell.problems);

    // A draft that cannot be sent says so in the preview.
    let mut day = limit(MARKET, Side::Buy, "0.001", "50000");
    if let OrderKind::Limit { tif, .. } = &mut day.kind {
        *tif = TimeInForce::Day;
    }
    assert!(!connection.preview(&day).unwrap().is_acceptable());
    assert_eq!(
        count(&exchange, "POST /v2/order"),
        0,
        "a preview places nothing"
    );
}

#[test]
fn one_row_that_cannot_be_read_does_not_hide_the_others() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.001", "49950");
    let good = place(connection.as_ref(), &draft, 1);
    let odd = place(connection.as_ref(), &draft, 2);
    exchange.rest.with_state(|s| s.unreadable.push(raw(&odd)));
    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, good);
}

#[test]
fn a_rate_limited_read_is_tried_again_and_a_revoked_key_is_an_authentication_error() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| s.rate_limit_next = 1);
    assert!(connection.open_orders().is_ok(), "the read was tried again");
    exchange.rest.with_state(|s| s.revoked = true);
    let error = connection.open_orders().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth, "{error:?}");
    assert!(!format!("{error:?}").contains(API_KEY));
}

#[derive(Default)]
struct Collect(std::sync::Mutex<Vec<crate::model::events::StreamEvent>>);

impl crate::model::events::EventSink for Collect {
    fn event(&self, event: crate::model::events::StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_stream_authenticates_then_subscribes_and_reports_orders_as_they_change() {
    use crate::model::events::StreamEvent;
    let exchange = BitvavoExchange::start_pushing();
    let connection = connect(&exchange);
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    wait_for("the stream to be live", || {
        sink.0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, StreamEvent::Connected))
    });
    let sent = exchange.stream.requests();
    assert_eq!(sent[0]["action"], "authenticate");
    assert_eq!(sent[0]["key"], API_KEY);
    assert_eq!(sent[0]["window"], 10_000);
    assert_eq!(sent[0]["signature"].as_str().map(str::len), Some(64));
    assert!(sent[0].get("secret").is_none());
    assert_eq!(sent[1]["action"], "subscribe");
    assert_eq!(sent[1]["channels"][0]["name"], "account");

    // The exchange announces what it does: a new order, then a cancel.
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    connection.cancel(std::slice::from_ref(&id)).unwrap();
    wait_for("both announcements", || {
        let events = sink.0.lock().unwrap();
        let statuses: Vec<OrderStatus> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Orders { orders, snapshot } => {
                    assert!(!snapshot, "Bitvavo sends no snapshot");
                    orders.iter().find(|o| o.id == id).map(|o| o.status)
                }
                _ => None,
            })
            .collect();
        statuses == [OrderStatus::Open, OrderStatus::Cancelled]
    });
    handle.stop();
}

#[test]
fn an_error_on_the_stream_ends_the_connection_with_its_code_and_a_new_one_is_made() {
    use crate::model::events::StreamEvent;
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    wait_for("the stream to be live", || {
        sink.0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, StreamEvent::Connected))
    });
    // Frames that are not ours are passed over.
    exchange.stream.push_raw("not json");
    exchange
        .stream
        .push_raw(r#"{"event":"fill","market":"BTC-EUR"}"#);
    exchange
        .stream
        .push_raw(r#"{"event":"order","orderId":"x"}"#);
    exchange
        .stream
        .push_raw(r#"{"event":"error","errorCode":309,"error":"Your signature is invalid"}"#);
    wait_for("the disconnect", || {
        sink.0.lock().unwrap().iter().any(|e| {
            matches!(e, StreamEvent::Disconnected { reason }
                if reason.contains("309") && reason.contains("signature"))
        })
    });
    wait_for("a second connection", || exchange.stream.connections() >= 2);
    wait_for("live again", || {
        sink.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, StreamEvent::Connected))
            .count()
            >= 2
    });
    assert!(
        sink.0
            .lock()
            .unwrap()
            .iter()
            .all(|e| !matches!(e, StreamEvent::Orders { .. })),
        "nothing that was not an order was made into one"
    );
    handle.stop();
}

#[test]
fn a_refused_subscription_is_a_failed_stream_and_never_a_connected_one() {
    use crate::model::events::StreamEvent;
    let exchange = BitvavoExchange::start();
    // As if Bitvavo did not take `"markets": "*"` (the specification allows it; no client was found
    // that sends it, and it was not tried with a key): 205, "Invalid parameter".
    exchange
        .stream
        .refuse_subscriptions(205, "Invalid parameter: markets");
    let connection = connect(&exchange);
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    wait_for("the failure", || {
        sink.0.lock().unwrap().iter().any(|e| {
            matches!(e, StreamEvent::Disconnected { reason }
                if reason.contains("205") && reason.contains("subscription"))
        })
    });
    // It is tried again, and fails again, and is never reported as live without events.
    wait_for("a second attempt", || exchange.stream.connections() >= 2);
    assert!(
        sink.0
            .lock()
            .unwrap()
            .iter()
            .all(|e| !matches!(e, StreamEvent::Connected)),
        "a stream whose subscription failed must not be reported as connected"
    );
    let sent = exchange.stream.requests();
    assert_eq!(sent[1]["action"], "subscribe");
    assert_eq!(sent[1]["channels"][0]["markets"], "*");
    handle.stop();
}

#[test]
fn a_stream_that_is_told_an_order_was_cancelled_by_ioc_shows_it_cancelled() {
    use crate::model::events::StreamEvent;
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    wait_for("the stream to be live", || {
        sink.0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, StreamEvent::Connected))
    });
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    // The order's own frame, with the status Bitvavo's older clients know for an IOC that did not
    // fill in full.
    let mut frame = exchange.rest.with_state(|s| {
        let order = s.orders.iter().find(|o| raw(&id) == o.id).expect("order");
        serde_json::json!({
            "orderId": order.id, "clientOrderId": order.client_id, "market": order.market,
            "created": order.created_ms, "updated": order.updated_ms, "side": "buy",
            "orderType": "limit", "amount": "0.001", "amountRemaining": "0.001",
            "price": "49950", "filledAmount": "0", "filledAmountQuote": "0", "timeInForce": "IOC"
        })
    });
    frame["status"] = serde_json::json!("canceledIOC");
    exchange.stream.push_order(&frame);
    wait_for("the order to be shown cancelled", || {
        sink.0.lock().unwrap().iter().any(|e| match e {
            StreamEvent::Orders { orders, .. } => orders
                .iter()
                .any(|o| o.id == id && o.status == OrderStatus::Cancelled),
            _ => false,
        })
    });
    handle.stop();
}

// ---- Looking an order up by its client id, and paging, without losing or repeating a row ----

/// An order made at `created_ms` that this connection never placed (made in Bitvavo's own app, or
/// filling the lists), directly in the exchange's books.
fn inject_order(exchange: &BitvavoExchange, market: &str, n: u32, created_ms: i64) -> OrderId {
    let id = format!("0a0a0a0a-0000-4000-8000-{n:012}");
    exchange.rest.with_state(|s| {
        s.orders.push(super::fake::FakeOrder {
            id: id.clone(),
            client_id: format!("0b0b0b0b-0000-4000-8000-{n:012}"),
            market: market.to_owned(),
            side: "buy".to_owned(),
            kind: "limit".to_owned(),
            tif: "GTC".to_owned(),
            amount: Some("0.001".to_owned()),
            amount_quote: None,
            price: Some("49950".to_owned()),
            trigger: None,
            post_only: false,
            status: "filled".to_owned(),
            filled: "0.001".to_owned(),
            created_ms,
            updated_ms: created_ms,
        });
    });
    OrderId::new(format!("{market}:{id}"))
}

#[test]
fn a_submission_is_asked_for_by_its_client_id_and_a_finished_one_the_lookup_cannot_see_is_read_from_the_list()
 {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let market = ProductId::new(MARKET);
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    let before = count(&exchange, "GET /v2/order");
    let found = connection
        .find_submission(&client(1), &market, 0)
        .unwrap()
        .expect("found");
    assert_eq!(found.id, id);
    assert_eq!(
        count(&exchange, "GET /v2/order"),
        before + 1,
        "asked for by client id"
    );
    // Bitvavo's answer for an order that is no longer active may be "no such order" (240): the
    // lists are read next, and the order is in them.
    exchange.rest.set_order(&raw(&id), "FILLED", "0.001");
    exchange
        .rest
        .with_state(|s| s.direct_lookup_open_only = true);
    let found = connection
        .find_submission(&client(1), &market, 0)
        .unwrap()
        .expect("found in the list");
    assert_eq!(found.id, id);
    assert_eq!(found.status, OrderStatus::Filled);
}

#[test]
fn a_lookup_that_could_not_read_everything_is_an_error_and_never_not_placed() {
    let exchange = BitvavoExchange::start();
    let connection = connect(&exchange);
    let market = ProductId::new(MARKET);
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    exchange.rest.set_order(&raw(&id), "FILLED", "0.001");
    exchange
        .rest
        .with_state(|s| s.direct_lookup_open_only = true);
    let now = SystemClock.now_ms();
    let other = inject_order(&exchange, MARKET, 1, now - 1000);

    // A row whose client id cannot be read might be the order asked for.
    exchange
        .rest
        .with_state(|s| s.unreadable_client_ids.push(raw(&other)));
    assert!(
        connection
            .find_submission(&client(9), &market, 0)
            .is_err_and(|e| e.kind == ErrorKind::OutcomeUnknown),
        "an unreadable row is not a miss"
    );
    exchange
        .rest
        .with_state(|s| s.unreadable_client_ids.clear());
    assert!(
        connection
            .find_submission(&client(9), &market, 0)
            .unwrap()
            .is_none(),
        "everything readable and not there: a real miss"
    );

    // The order itself is listed but cannot be read: not a miss either.
    exchange.rest.with_state(|s| s.unreadable.push(raw(&id)));
    assert!(
        connection.find_submission(&client(1), &market, 0).is_err(),
        "an unreadable order of ours is an error"
    );
    exchange.rest.with_state(|s| s.unreadable.clear());

    // A page that cannot be walked back to the start of the window (a thousand orders at one
    // millisecond: asking again returns the same page) is an error, not a miss.
    for n in 10..1_011 {
        inject_order(&exchange, MARKET, n, now);
    }
    let result = connection.find_submission(&client(9), &market, now - 5000);
    assert!(
        result.is_err_and(|e| e.kind == ErrorKind::OutcomeUnknown),
        "a window that could not be read to its start"
    );
}

#[test]
fn a_lookup_reads_back_through_many_pages_and_uses_the_window_on_bitvavos_clock() {
    let exchange = BitvavoExchange::start();
    // This computer's clock is an hour ahead of Bitvavo's.
    let connection = exchange
        .broker()
        .connect(&credentials(), &exchange.env(Arc::new(Skewed(3_600_000))))
        .expect("connects");
    let market = ProductId::new(MARKET);
    let id = place(
        connection.as_ref(),
        &limit(MARKET, Side::Buy, "0.001", "49950"),
        1,
    );
    exchange.rest.set_order(&raw(&id), "FILLED", "0.001");
    exchange
        .rest
        .with_state(|s| s.direct_lookup_open_only = true);
    // Twelve hundred newer orders push ours onto a second page of the list.
    let now = SystemClock.now_ms();
    exchange
        .rest
        .with_state(|s| s.orders[0].created_ms = now - 5000);
    for n in 0..1_200 {
        inject_order(&exchange, MARKET, 100 + n, now - 4000 + i64::from(n));
    }
    // What the application kept is on its own clock: an hour ahead.
    let since = Skewed(3_600_000).now_ms() - 60_000;
    let found = connection
        .find_submission(&client(1), &market, since)
        .unwrap()
        .expect("found on the second page");
    assert_eq!(found.id, id);
}

fn ids_of(page: &crate::model::orders::Page<crate::model::types::LiveOrder>) -> Vec<OrderId> {
    page.items.iter().map(|o| o.id.clone()).collect()
}

#[test]
fn order_history_neither_drops_nor_repeats_orders_that_share_a_millisecond_whichever_way_end_is_read()
 {
    for exclusive in [false, true] {
        for limit_size in [1u32, 2, 3] {
            let exchange = BitvavoExchange::start();
            exchange.rest.with_state(|s| s.end_exclusive = exclusive);
            let connection = connect(&exchange);
            let now = SystemClock.now_ms();
            let mut expected = Vec::new();
            for (n, offset) in [(1, 0), (2, 0), (3, 0), (4, 0), (5, 10), (6, 20)] {
                expected.push(inject_order(&exchange, MARKET, n, now - 1000 - offset));
            }
            expected.sort();
            let filter = HistoryFilter {
                product: Some(ProductId::new(MARKET)),
                limit: limit_size,
                ..HistoryFilter::default()
            };
            let mut seen = Vec::new();
            let mut cursor: Option<String> = None;
            for _ in 0..30 {
                let page = connection
                    .order_history(&filter, cursor.as_deref())
                    .unwrap();
                seen.extend(ids_of(&page));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            assert!(cursor.is_none(), "the walk ends (limit {limit_size})");
            let mut sorted = seen.clone();
            sorted.sort();
            assert_eq!(
                sorted, expected,
                "every order once (limit {limit_size}, end excluded: {exclusive})"
            );
        }
    }
}

#[test]
fn fills_of_several_markets_are_paged_without_skipping_a_busy_one() {
    for exclusive in [false, true] {
        let exchange = BitvavoExchange::start();
        exchange.rest.with_state(|s| s.end_exclusive = exclusive);
        let connection = connect(&exchange);
        // Both markets are ones the account uses.
        place(
            connection.as_ref(),
            &limit(MARKET, Side::Buy, "0.001", "49950"),
            1,
        );
        place(
            connection.as_ref(),
            &limit(OTHER_MARKET, Side::Buy, "0.01", "2995"),
            2,
        );
        let now = SystemClock.now_ms();
        let times: [(&str, &str, i64); 7] = [
            (MARKET, "a1", 100),
            (MARKET, "a2", 200),
            (MARKET, "a3", 300),
            (MARKET, "a4", 400),
            (OTHER_MARKET, "b1", 250),
            (OTHER_MARKET, "b2", 350),
            (OTHER_MARKET, "b3", 350),
        ];
        exchange.rest.with_state(|s| {
            for (market, id, ago) in times {
                s.trades.push(FakeTrade {
                    id: id.to_owned(),
                    order_id: "00000000-0000-4000-8000-0000000000aa".to_owned(),
                    market: market.to_owned(),
                    side: "buy".to_owned(),
                    amount: "0.001".to_owned(),
                    price: "50000".to_owned(),
                    time_ms: now - 60_000 - ago,
                });
            }
        });
        for limit_size in [1u32, 2, 3] {
            let filter = FillFilter {
                limit: limit_size,
                ..FillFilter::default()
            };
            let mut seen: Vec<String> = Vec::new();
            let mut cursor: Option<String> = None;
            for _ in 0..40 {
                let page = connection.fills(&filter, cursor.as_deref()).unwrap();
                seen.extend(page.items.iter().map(|f| f.id.clone()));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            assert!(cursor.is_none(), "the walk ends");
            let mut sorted = seen.clone();
            sorted.retain(|id| !id.is_empty());
            let injected: Vec<&String> = seen
                .iter()
                .filter(|id| ["a1", "a2", "a3", "a4", "b1", "b2", "b3"].contains(&id.as_str()))
                .collect();
            assert_eq!(
                injected.len(),
                7,
                "every trade, once (limit {limit_size}, end excluded: {exclusive}): {seen:?}"
            );
            let unique: std::collections::BTreeSet<&String> = seen.iter().collect();
            assert_eq!(unique.len(), seen.len(), "none twice: {seen:?}");
        }
    }
}

#[test]
fn an_order_from_outside_is_known_by_its_market_before_the_stream_passes_it_on() {
    use crate::model::events::{EventSink, StreamEvent};
    use std::sync::Mutex;

    /// What the application does when an order changes: reads the fills of the account.
    struct ReadsFills {
        connection: Mutex<Option<Arc<dyn Connection>>>,
        asked: Mutex<Vec<String>>,
        exchange_markets: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    }
    impl EventSink for ReadsFills {
        fn event(&self, event: StreamEvent) {
            if !matches!(event, StreamEvent::Orders { .. }) {
                return;
            }
            let connection = self.connection.lock().unwrap().clone();
            if let Some(connection) = connection {
                let before = (self.exchange_markets)().len();
                let _ = connection.fills(&FillFilter::default(), None);
                let markets = (self.exchange_markets)();
                self.asked
                    .lock()
                    .unwrap()
                    .extend(markets.into_iter().skip(before));
            }
        }
    }

    let exchange = Arc::new(BitvavoExchange::start_pushing());
    let ours: Arc<dyn Connection> = Arc::from(connect(&exchange));
    let probe = Arc::clone(&exchange);
    let sink = Arc::new(ReadsFills {
        connection: Mutex::new(Some(Arc::clone(&ours))),
        asked: Mutex::new(Vec::new()),
        exchange_markets: Arc::new(move || probe.rest.with_state(|s| s.trade_markets.clone())),
    });
    let mut handle = ours.open_stream(sink.clone()).unwrap();
    wait_for("the stream to be live", || {
        exchange.stream.requests().len() >= 2
    });
    // Another connection (Bitvavo's own app, say) places an order in a market this one never read.
    let elsewhere = connect(&exchange);
    place(
        elsewhere.as_ref(),
        &limit(OTHER_MARKET, Side::Buy, "0.01", "2995"),
        7,
    );
    wait_for("the fills to be read on that event", || {
        !sink.asked.lock().unwrap().is_empty()
    });
    assert!(
        sink.asked.lock().unwrap().iter().any(|m| m == OTHER_MARKET),
        "the order's market is among those the fills were read from: {:?}",
        sink.asked.lock().unwrap()
    );
    handle.stop();
}
