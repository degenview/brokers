//! Placing, previewing and cancelling, against the fake endpoints, which check every signature.

use std::time::Duration;

use serde_json::json;

use super::fake::{HyperliquidExchange, MARKET, credentials};
use super::{DESCRIPTOR, Hyperliquid};
use rust_decimal::Decimal;

use crate::adapter::{Broker, Connection};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, FillFilter, OrderChange};
use crate::model::pending::new_client_order_id;
use crate::model::types::{
    ClientOrderId, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType,
    ProductId, Side, TifKind, TimeInForce,
};
use crate::model::validate::validate_draft;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &HyperliquidExchange) -> Box<dyn Connection> {
    Hyperliquid
        .connect(&credentials(), &exchange.env())
        .expect("connect")
}

fn id() -> ClientOrderId {
    new_client_order_id(&DESCRIPTOR.client_id).unwrap()
}

fn draft(side: Side, kind: OrderKind) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(MARKET),
        side,
        kind,
        approved: Default::default(),
        reduce_only: false,
    }
}

fn limit(side: Side, price: &str, size: &str, tif: TimeInForce, post_only: bool) -> OrderDraft {
    draft(
        side,
        OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif,
            post_only,
        },
    )
}

fn resting() -> OrderDraft {
    limit(
        Side::Buy,
        "89000",
        "0.001",
        TimeInForce::GoodTilCancelled,
        false,
    )
}

fn market(side: Side, size: &str) -> OrderDraft {
    draft(
        side,
        OrderKind::Market {
            size: OrderSize::Base(d(size)),
        },
    )
}

fn sent(exchange: &HyperliquidExchange) -> usize {
    exchange.rest.with_state(|s| s.actions.len())
}

#[test]
fn an_order_is_sent_with_exactly_the_confirmed_figures_and_ends_by_itself() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let client_id = id();
    let placed = connection.place(&resting(), &client_id).unwrap();
    let action = exchange.rest.with_state(|s| s.actions[0].clone());
    let order = &action["action"]["orders"][0];
    assert_eq!((&order["a"], &order["b"]), (&json!(10_142), &json!(true)));
    assert_eq!(
        (&order["p"], &order["s"]),
        (&json!("89000"), &json!("0.001"))
    );
    assert_eq!(order["r"], json!(false));
    assert_eq!(order["t"], json!({"limit": {"tif": "Gtc"}}));
    let nonce = action["nonce"].as_u64().unwrap();
    let lives = action["expiresAfter"].as_u64().unwrap() - nonce;
    assert!((60_000..61_000).contains(&lives), "{lives}");
    assert_eq!(action["vaultAddress"], json!(null));

    let read = connection.order(&placed.order_id).unwrap();
    assert_eq!(read.client_id, Some(client_id));
    assert_eq!(
        (read.status, read.order_type),
        (OrderStatus::Open, OrderType::Limit)
    );
    assert_eq!(connection.open_orders().unwrap(), [read]);
}

#[test]
fn two_orders_in_one_millisecond_have_different_nonces() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    for _ in 0..5 {
        connection.place(&resting(), &id()).unwrap();
    }
    let mut nonces: Vec<u64> = exchange.rest.with_state(|s| {
        s.actions
            .iter()
            .map(|a| a["nonce"].as_u64().unwrap())
            .collect()
    });
    nonces.dedup();
    assert_eq!(nonces.len(), 5);
}

#[test]
fn a_clock_that_is_off_does_not_make_orders_arrive_late() {
    let exchange = HyperliquidExchange::start();
    for skew in [-3_600_000, 3_600_000] {
        exchange.rest.with_state(|s| s.clock_skew_ms = skew);
        connect(&exchange).place(&resting(), &id()).unwrap();
    }
}

/// The time an order dies is the exchange's, whatever happens to this computer's clock meanwhile:
/// an order that could arrive an hour later would arrive after it was called never placed.
#[test]
fn setting_the_clock_while_connected_does_not_move_when_an_order_dies() {
    let exchange = HyperliquidExchange::start();
    let clock = std::sync::Arc::new(crate::testing::ManualClock::new(0));
    let env = exchange.env_at(clock.clone());
    let connection = Hyperliquid.connect(&credentials(), &env).unwrap();
    for step in [3_600_000, -7_200_000] {
        clock.set_ahead(step);
        connection.place(&resting(), &id()).unwrap();
        let expires = exchange
            .rest
            .with_state(|s| s.actions.last().unwrap()["expiresAfter"].as_i64().unwrap());
        let left = expires - crate::adapter::Clock::now_ms(&crate::adapter::SystemClock);
        assert!((50_000..=61_000).contains(&left), "{step}: {left}");
    }
}

/// The reads before a market order can take most of a minute. Its time starts after them, the
/// record names the very end that was signed, and the order is not called "never placed" before that
/// end is well past, however long anybody waited or whatever the computer's clock says.
#[test]
fn an_order_is_not_given_up_while_the_exchange_could_still_take_it() {
    use crate::model::pending::{MemoryJournal, PendingJournal};
    use crate::submit::{self, EXPIRED_MARGIN_MS, Reconciled, SETTLE_MS};
    let exchange = HyperliquidExchange::start();
    let clock = std::sync::Arc::new(crate::testing::ManualClock::new(0));
    let env = exchange.env_at(clock.clone());
    let connection = Hyperliquid.connect(&credentials(), &env).unwrap();
    let journal = MemoryJournal::new();
    let time = || exchange.rest.with_state(|s| s.server_now());
    let asked = time();
    exchange.rest.with_state(|s| {
        s.slow_answer = Some(("l2Book".to_owned(), clock.clone(), 46_000));
        s.drop_next_action = true;
    });
    let error = submit::submit(
        connection.as_ref(),
        &journal,
        &market(Side::Buy, "0.001"),
        &id(),
        clock.as_ref(),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    let entry = journal.unresolved(super::ID).unwrap().remove(0);
    let ends = entry.expires_ms.unwrap();
    let signed = exchange
        .rest
        .with_state(|s| s.actions.last().unwrap()["expiresAfter"].as_i64().unwrap());
    assert_eq!(ends, signed);
    assert!(ends - asked >= 46_000 + 60_000, "{}", ends - asked);

    let settle = |waited| submit::reconcile(connection.as_ref(), &journal, &entry, waited).unwrap();
    // The old rule's two minutes since the user pressed the button, and any wait at all.
    clock.advance(SETTLE_MS - (time() - asked));
    assert_eq!(settle(Duration::MAX), Reconciled::NotListedYet);
    clock.set_ahead(3_600_000);
    assert_eq!(settle(Duration::MAX), Reconciled::NotListedYet);
    clock.set_ahead(-7_200_000);
    clock.advance(ends + EXPIRED_MARGIN_MS - time() - 2_000);
    assert_eq!(settle(Duration::MAX), Reconciled::NotListedYet);
    clock.advance(3_000);
    assert_eq!(settle(Duration::ZERO), Reconciled::NotPlaced);
    assert!(journal.unresolved(super::ID).unwrap().is_empty());
}

/// What fails before anything is sent is never an order that may be live.
#[test]
fn a_book_that_cannot_be_read_leaves_nothing_to_confirm() {
    use crate::model::pending::{MemoryJournal, PendingJournal};
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let journal = MemoryJournal::new();
    exchange.rest.with_state(|s| {
        s.answers.insert("l2Book".to_owned(), (500, json!(null)));
    });
    let error = crate::submit::submit(
        connection.as_ref(),
        &journal,
        &market(Side::Buy, "0.001"),
        &id(),
        &crate::adapter::SystemClock,
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("Nothing was sent"), "{error}");
    assert!(journal.unresolved(super::ID).unwrap().is_empty());
    assert_eq!(sent(&exchange), 0);
}

/// Some proxy's "not found" is no word from the exchange about the order.
#[test]
fn an_order_answered_with_not_found_may_be_live() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| s.fail_next_action = Some(404));
    let error = connection.place(&resting(), &id()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{error:?}");
}

/// Every order the interface can make passes the crate's own checks and the exchange's.
#[test]
fn what_the_rules_allow_the_exchange_takes() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let spec = connection.product(&ProductId::new(MARKET)).unwrap();
    let caps = connection.capabilities(&spec);
    assert_eq!(caps.order_types, [OrderType::Market, OrderType::Limit]);
    assert_eq!(
        caps.tif,
        [TifKind::GoodTilCancelled, TifKind::ImmediateOrCancel]
    );
    assert!(!caps.native_edit && !caps.atomic_replace && !caps.quote_sized_market);
    let gtc = TimeInForce::GoodTilCancelled;
    for order in [
        resting(),
        limit(Side::Sell, "90500", "0.00012", gtc, true),
        limit(
            Side::Buy,
            "90020",
            "0.5",
            TimeInForce::ImmediateOrCancel,
            false,
        ),
        limit(Side::Buy, "90010", "1", gtc, false),
        market(Side::Sell, "0.01"),
    ] {
        assert!(validate_draft(&spec, &caps, &order, spec.fetched_ms).is_empty());
        let preview = connection.preview(&order).unwrap();
        assert!(preview.is_acceptable(), "{order:?}: {:?}", preview.problems);
        connection.place(&order, &id()).unwrap();
    }
}

#[test]
fn a_market_order_trades_at_once_and_shows_the_price_it_got() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let placed = connection.place(&market(Side::Buy, "1"), &id()).unwrap();
    let action = exchange.rest.with_state(|s| s.actions[0].clone());
    let order = &action["action"]["orders"][0];
    assert_eq!(order["t"], json!({"limit": {"tif": "Ioc"}}));
    assert_eq!(order["p"], "94504", "5% above the middle, on the step");

    // Before any list of trades was read, the answer's average stands.
    let read = connection.order(&placed.order_id).unwrap();
    assert_eq!(read.status, OrderStatus::Filled);
    assert_eq!(
        (read.order_type, read.limit_price),
        (OrderType::Market, None)
    );
    assert_eq!(read.average_price, Some(d("90016")));
    let fills = connection.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(fills.items.len(), 2);
    let whole = connection.order(&placed.order_id).unwrap();
    assert_eq!(whole.average_price, Some(d("90016")));
    assert!(whole.fees > Decimal::ZERO);
}

/// The user agreed to a worst price. The market may move before the order is sent; the price it is
/// sent with does not follow it past that.
#[test]
fn a_market_order_never_goes_out_worse_than_what_was_approved() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let mut order = market(Side::Buy, "0.001");
    order.approved.worst_price = connection.preview(&order).unwrap().worst_price;
    assert_eq!(order.approved.worst_price, Some(d("94504")));
    let book = |bid: &str, ask: &str| {
        let level = |price: &str| vec![(price.to_owned(), "1".to_owned())];
        let sides = [level(bid), level(ask)];
        exchange.rest.with_state(|s| s.book = Some(sides));
    };
    let last_price = || {
        exchange
            .rest
            .with_state(|s| s.actions.last().unwrap()["action"]["orders"][0]["p"].clone())
    };
    // Up 2%: 5% from there would be worse than what was approved.
    book("91800", "91810");
    connection.place(&order, &id()).unwrap();
    assert_eq!(last_price(), "94504");
    // Down: the bound follows the market, to the user's favour.
    book("85000", "85010");
    connection.place(&order, &id()).unwrap();
    assert_eq!(last_price(), "89255");
    // Past it: nothing is sent.
    let before = sent(&exchange);
    book("95000", "95010");
    let error = connection.place(&order, &id()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("94504"), "{error}");
    book("60000", "95010");
    assert!(connection.place(&order, &id()).is_err());
    assert_eq!(sent(&exchange), before);
}

#[test]
fn a_market_order_larger_than_the_book_fills_in_part_and_ends() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let placed = connection.place(&market(Side::Sell, "9"), &id()).unwrap();
    let read = connection.order(&placed.order_id).unwrap();
    assert_eq!(
        read.status,
        OrderStatus::Cancelled,
        "not filled: a part of it was"
    );
    assert_eq!(read.filled_size, d("2.5"));
    assert!(read.reason.is_some());
    assert!(connection.open_orders().unwrap().is_empty());
}

#[test]
fn what_the_exchange_refuses_is_said_in_its_words_and_leaves_nothing() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let gtc = TimeInForce::GoodTilCancelled;
    let ioc = TimeInForce::ImmediateOrCancel;
    for (order, says) in [
        (limit(Side::Buy, "90010", "1", gtc, true), "Post only"),
        (
            limit(Side::Buy, "89000", "1", ioc, false),
            "immediately match",
        ),
    ] {
        let error = connection.place(&order, &id()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Rejected);
        assert!(error.to_string().contains(says), "{error}");
    }
    exchange.rest.with_state(|s| s.refuse_create = true);
    let poor = connection.place(&resting(), &id()).unwrap_err();
    assert!(poor.to_string().contains("insufficient spot balance"));
    assert!(exchange.rest.with_state(|s| s.orders.is_empty()));
}

#[test]
fn an_order_that_cannot_be_right_is_never_sent() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let gtc = TimeInForce::GoodTilCancelled;
    let mut elsewhere = resting();
    elsewhere.product = ProductId::new("BTC");
    let mut no_prices = market(Side::Buy, "100");
    no_prices.product = ProductId::new("PURR/USDC");
    for order in [
        limit(Side::Buy, "89000.5", "0.001", gtc, false),
        limit(Side::Buy, "89000", "0.0000015", gtc, false),
        limit(Side::Buy, "89000", "0.0001", gtc, false),
        limit(Side::Buy, "89000", "0.001", TimeInForce::FillOrKill, false),
        draft(
            Side::Buy,
            OrderKind::Market {
                size: OrderSize::Quote(d("100")),
            },
        ),
        elsewhere,
        no_prices,
    ] {
        let error = connection.place(&order, &id()).unwrap_err();
        assert!(
            matches!(error.kind, ErrorKind::Invalid | ErrorKind::Unsupported),
            "{order:?}: {error:?}"
        );
    }
    let strange = connection.place(&resting(), &ClientOrderId::new("mine"));
    assert_eq!(strange.unwrap_err().kind, ErrorKind::Invalid);
    // The prices cannot be read: a market order has no bound, and nothing was sent to be unsure of.
    exchange
        .rest
        .with_state(|s| s.answers.insert("l2Book".to_owned(), (500, json!(null))));
    let blind = connection
        .place(&market(Side::Buy, "1"), &id())
        .unwrap_err();
    assert_eq!(blind.kind, ErrorKind::Invalid);
    assert_eq!(sent(&exchange), 0);
}

#[test]
fn an_answer_that_does_not_come_or_cannot_be_read_leaves_the_outcome_open() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    exchange
        .rest
        .with_state(|s| s.drop_reply_after_create = true);
    let lost = id();
    let error = connection.place(&resting(), &lost).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert!(connection.find_by_client_id(&lost, 0).unwrap().is_some());

    exchange.rest.with_state(|s| s.drop_next_action = true);
    let never = id();
    let error = connection.place(&resting(), &never).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert!(connection.find_by_client_id(&never, 0).unwrap().is_none());

    for answer in [
        json!({"type": "default"}),
        json!({"type": "order", "data": {"statuses": ["waitingForFill"]}}),
        json!({"type": "order", "data": {"statuses": [{"error": "Order with this cloid already exists"}]}}),
    ] {
        exchange
            .rest
            .with_state(|s| s.answer_create = Some(answer.clone()));
        let error = connection.place(&resting(), &id()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{answer}");
    }
}

#[test]
fn an_order_signed_by_a_removed_api_wallet_is_a_dead_key_and_the_next_read_says_so() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| s.revoked = true);
    assert_eq!(
        connection.place(&resting(), &id()).unwrap_err().kind,
        ErrorKind::Auth
    );
    assert_eq!(connection.balances().unwrap_err().kind, ErrorKind::Auth);
}

fn outcomes(connection: &dyn Connection, ids: &[OrderId]) -> Vec<CancelOutcome> {
    connection
        .cancel(ids)
        .unwrap()
        .into_iter()
        .map(|result| result.outcome)
        .collect()
}

#[test]
fn orders_are_cancelled_together_and_each_is_answered_for() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let ids: Vec<OrderId> = (0..3)
        .map(|_| connection.place(&resting(), &id()).unwrap().order_id)
        .collect();
    exchange.rest.set_order(&ids[1].0, "FILLED", "0.001");
    exchange.rest.set_order(&ids[2].0, "CANCELLED", "0");
    let before = sent(&exchange);
    let mut asked = ids.clone();
    asked.push(OrderId::new("77"));
    asked.push(OrderId::new("not a number"));
    assert_eq!(
        outcomes(connection.as_ref(), &asked),
        [
            CancelOutcome::Requested,
            CancelOutcome::AlreadyFilled,
            CancelOutcome::NotFound,
            CancelOutcome::NotFound,
            CancelOutcome::NotFound,
        ]
    );
    assert_eq!(sent(&exchange), before + 1, "one signed action for all");
    assert_eq!(
        connection.order(&ids[0]).unwrap().status,
        OrderStatus::Cancelled
    );
}

/// After a restart nothing is remembered: the order's market is read before it is cancelled.
#[test]
fn an_order_from_before_the_restart_is_cancelled_in_its_own_market() {
    let exchange = HyperliquidExchange::start();
    let placed = connect(&exchange).place(&resting(), &id()).unwrap();
    let later = connect(&exchange);
    assert_eq!(
        outcomes(later.as_ref(), &[placed.order_id]),
        [CancelOutcome::Requested]
    );
}

#[test]
fn a_cancel_whose_answer_is_lost_is_unknown_and_a_perpetuals_order_is_not_touched() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let placed = connection.place(&resting(), &id()).unwrap();
    exchange.rest.with_state(|s| s.drop_next_action = true);
    assert!(matches!(
        outcomes(connection.as_ref(), &[placed.order_id])[..],
        [CancelOutcome::Unknown(_)]
    ));
    exchange.rest.with_state(|s| {
        s.extra_orders.insert(
            String::new(),
            vec![
                json!({"coin": "BTC", "side": "B", "limitPx": "1", "sz": "20", "origSz": "20",
                "oid": 5, "timestamp": 5, "orderType": "Limit"}),
            ],
        );
    });
    let before = sent(&exchange);
    assert_eq!(
        outcomes(connection.as_ref(), &[OrderId::new("5")]),
        [CancelOutcome::NotFound]
    );
    assert_eq!(sent(&exchange), before);
}

#[test]
fn an_edit_is_refused_with_the_reason_and_sends_nothing() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let placed = connection.place(&resting(), &id()).unwrap();
    let order: LiveOrder = connection.order(&placed.order_id).unwrap();
    let change = OrderChange {
        price: Some(d("88000")),
        ..OrderChange::default()
    };
    let before = sent(&exchange);
    for error in [
        connection.preview_edit(&order, &change).unwrap_err(),
        connection.amend(&order, &change).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert!(error.to_string().contains("Cancel this order"));
    }
    assert_eq!(sent(&exchange), before);
}

#[test]
fn a_preview_sends_nothing_and_reads_the_accounts_rates_once() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    for _ in 0..3 {
        let preview = connection.preview(&resting()).unwrap();
        assert_eq!(preview.quote_size, Some(d("89")));
        assert_eq!(preview.fees, Some(d("0.0356")));
    }
    assert_eq!(exchange.rest.count("userFees"), 1);
    assert_eq!(sent(&exchange), 0);
    let off_step = limit(
        Side::Buy,
        "89000.5",
        "0.001",
        TimeInForce::GoodTilCancelled,
        false,
    );
    assert_eq!(
        connection.preview(&off_step).unwrap_err().kind,
        ErrorKind::Invalid
    );
}
