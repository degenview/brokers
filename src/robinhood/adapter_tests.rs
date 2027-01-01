//! The adapter against the fake exchange, both with fee tiers and without.

use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Robinhood;
use super::descriptor::{FIELD_ORDERS, ORDERS_WITHOUT_FEE_TIERS};
use super::fake::{ACCOUNT, FakeRobinhood, MARKET, credentials};
use crate::adapter::{Broker, Connection, Env, StreamTiming, SystemClock};
use crate::error::ErrorKind;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::orders::{CancelOutcome, FillFilter, HistoryFilter};
use crate::model::test_support::d;
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, ProductId, Side,
    TifKind, TimeInForce,
};

fn connect(exchange: &FakeRobinhood) -> Box<dyn Connection> {
    let env = Env::default()
        .with_clock(Arc::new(SystemClock))
        .with_loopback_base_url(exchange.url())
        .with_request_gap(Duration::from_millis(1));
    Robinhood.connect(&credentials(), &env).expect("connects")
}

fn limit(side: Side, size: &str, price: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(MARKET),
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

fn market(side: Side, size: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(MARKET),
        side,
        kind: OrderKind::Market {
            size: OrderSize::Base(d(size)),
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

/// The requests that used a version of the API's path.
fn used(exchange: &FakeRobinhood, prefix: &str) -> usize {
    exchange
        .requests()
        .iter()
        .filter(|r| r.path().starts_with(prefix))
        .count()
}

#[test]
fn the_account_balances_markets_and_prices_are_read() {
    for fee_tiers in [true, false] {
        let exchange = FakeRobinhood::start(fee_tiers);
        let connection = connect(&exchange);
        assert_eq!(connection.session().accounts[0].id.as_str(), ACCOUNT);
        assert!(connection.session().permissions.can_trade);
        assert!(!connection.session().permissions.can_transfer);

        let balances = connection.balances().expect("balances");
        let of = |asset: &str| {
            balances
                .iter()
                .find(|b| b.asset == asset)
                .map(|b| (b.available, b.held))
        };
        assert_eq!(of("USD"), Some((d("10000"), d("0"))));
        assert_eq!(of("BTC"), Some((d("0.4"), d("0.1"))));

        let products = connection.products().expect("markets");
        assert_eq!(products.len(), 1);
        assert_eq!(products[0].price_increment, d("0.01"));
        assert!(connection.capabilities(&products[0]).is_tradable());
        assert!(!connection.capabilities(&products[0]).native_edit);

        let quote = connection.quote(&ProductId::new(MARKET)).expect("a price");
        assert_eq!((quote.bid, quote.ask), (Some(d("49990")), Some(d("50000"))));
        let fees = connection.fee_summary().expect("fees");
        assert_eq!(fees.taker_rate, fee_tiers.then(|| d("0.0085")));
        assert_eq!(exchange.with_state(|s| s.refused_signatures), 0);
    }
}

#[test]
fn each_kind_of_account_uses_its_own_version_of_the_api() {
    for (fee_tiers, mine, other) in [(true, "/api/v2/", "/api/v1/"), (false, "/api/v1/", "")] {
        let exchange = FakeRobinhood::start(fee_tiers);
        let connection = connect(&exchange);
        connection.products().expect("markets");
        connection
            .preview(&market(Side::Buy, "0.001"))
            .expect("a preview");
        connection
            .place(
                &limit(Side::Buy, "0.001", "50000"),
                &ClientOrderId::new("c-1"),
            )
            .expect("placed");
        assert!(used(&exchange, mine) > 0);
        if !other.is_empty() {
            assert_eq!(used(&exchange, other), 0, "fee tiers never use version 1");
        }
        assert_eq!(exchange.with_state(|s| s.refused_signatures), 0);
    }
}

#[test]
fn a_preview_is_an_estimate_and_says_so() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let preview = connection
        .preview(&market(Side::Buy, "0.01"))
        .expect("a preview");
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.estimated_average_price, Some(d("50000")));
    assert_eq!(preview.quote_size, Some(d("500")));
    assert_eq!(preview.fees, Some(d("4.25")));
    assert_eq!(preview.order_total, Some(d("504.25")));
    assert!(preview.warnings[0].contains("estimate"));
    let sale = connection
        .preview(&limit(Side::Sell, "0.01", "60000"))
        .expect("a preview");
    assert_eq!(sale.order_total, Some(d("594.9")));
    assert_eq!(sale.estimated_average_price, None);
    assert!(exchange.with_state(|s| s.place_requests) == 0);

    // Without fee tiers the spread is in the price and there is no fee.
    let other = FakeRobinhood::start(false);
    let spread = connect(&other);
    let preview = spread
        .preview(&market(Side::Buy, "0.01"))
        .expect("a preview");
    assert_eq!((preview.fees, preview.order_total), (None, Some(d("500"))));
    assert!(preview.warnings.iter().any(|w| w.contains("spread")));
}

#[test]
fn a_preview_refuses_what_the_account_cannot_pay_for() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    for draft in [
        limit(Side::Buy, "1", "50000"),
        limit(Side::Sell, "0.45", "50000"),
    ] {
        let preview = connection.preview(&draft).expect("a preview");
        assert!(!preview.is_acceptable(), "{draft:?}");
    }
}

#[test]
fn an_order_is_placed_read_cancelled_and_its_fills_listed() {
    for fee_tiers in [true, false] {
        let exchange = FakeRobinhood::start(fee_tiers);
        let connection = connect(&exchange);
        let client = ClientOrderId::new("c-1");
        let placed = connection
            .place(&limit(Side::Buy, "0.001", "50000"), &client)
            .expect("placed");
        let order = connection.order(&placed.order_id).expect("the order");
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.limit_price, Some(d("50000")));
        assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
        assert_eq!(connection.open_orders().expect("open").len(), 1);
        assert_eq!(
            connection
                .find_by_client_id(&client, 0)
                .expect("a lookup")
                .map(|o| o.id),
            Some(placed.order_id.clone())
        );

        exchange.set_order(placed.order_id.as_str(), "OPEN", "0.0004");
        let partial = connection.order(&placed.order_id).expect("the order");
        assert_eq!(partial.status, OrderStatus::Open);
        assert_eq!(partial.filled_size, d("0.0004"));
        assert_eq!(
            connection.open_orders().expect("open").len(),
            1,
            "a partly filled order is still open"
        );

        let cancelled = connection
            .cancel(std::slice::from_ref(&placed.order_id))
            .expect("a cancel");
        assert_eq!(cancelled[0].outcome, CancelOutcome::Requested);
        assert!(connection.open_orders().expect("open").is_empty());

        let fills = connection
            .fills(&FillFilter::default(), None)
            .expect("fills")
            .items;
        assert_eq!(fills.len(), 1);
        assert_eq!((fills[0].size, fills[0].price), (d("0.0004"), d("50000")));
        assert_eq!(fills[0].fee, if fee_tiers { d("0.17") } else { d("0") });
        let again = connection
            .fills(&FillFilter::default(), None)
            .expect("fills")
            .items;
        assert_eq!(again[0].id, fills[0].id, "the same execution, the same id");

        let history = connection
            .order_history(&HistoryFilter::default(), None)
            .expect("history");
        assert_eq!(history.items[0].status, OrderStatus::Cancelled);
        assert_eq!(exchange.with_state(|s| s.refused_signatures), 0);
    }
}

#[test]
fn robinhood_is_marked_as_for_us_customers_only() {
    assert!(Robinhood.descriptor().us_only);
}

#[test]
fn a_day_limit_order_is_offered_with_fee_tiers_only() {
    for fee_tiers in [true, false] {
        let exchange = FakeRobinhood::start(fee_tiers);
        let connection = connect(&exchange);
        let spec = connection
            .product(&ProductId::new(MARKET))
            .expect("a market");
        let capabilities = connection.capabilities(&spec);
        assert_eq!(capabilities.tif.contains(&TifKind::Day), fee_tiers);
        assert!(capabilities.stop_limit_tif.contains(&TifKind::Day));
        // Good til cancelled is taken either way.
        connection
            .place(
                &limit(Side::Buy, "0.001", "50000"),
                &ClientOrderId::new("c-1"),
            )
            .expect("placed");
    }
}

#[test]
fn a_buy_on_an_account_that_only_sells_is_a_problem() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    exchange.with_state(|s| s.account_sell_only = true);
    let problems = |side| {
        connection
            .preview(&limit(side, "0.001", "50000"))
            .expect("preview")
            .problems
    };
    assert_eq!(
        problems(Side::Buy)[0].text,
        "This Robinhood account only accepts sales right now."
    );
    assert!(problems(Side::Sell).is_empty());
}

#[test]
fn a_cancel_of_a_finished_or_unknown_order_says_which() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let placed = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    exchange.set_order(placed.order_id.as_str(), "FILLED", "0.001");
    let results = connection
        .cancel(&[
            placed.order_id.clone(),
            OrderId::new("00000000-0000-4000-8000-999999999999"),
        ])
        .expect("a cancel");
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);
    assert_eq!(results[1].outcome, CancelOutcome::NotFound);
    // An id that could change the signed address is never sent.
    let odd = connection.cancel(&[OrderId::new("../accounts")]);
    assert_eq!(
        odd.map(|_| ()).map_err(|e| e.kind),
        Err(ErrorKind::NotFound)
    );
}

#[test]
fn a_lost_reply_is_unknown_and_found_by_its_client_id() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    exchange.with_state(|s| s.drop_reply_after_create = true);
    let client = ClientOrderId::new("c-1");
    let error = connection
        .place(&limit(Side::Buy, "0.001", "50000"), &client)
        .expect_err("no answer");
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert!(
        connection
            .find_by_client_id(&client, 0)
            .expect("a lookup")
            .is_some()
    );
    assert_eq!(exchange.with_state(|s| s.place_requests), 1, "sent once");
}

#[test]
fn a_refusal_carries_robinhoods_words() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    exchange.with_state(|s| s.refuse_create = true);
    let error = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect_err("refused");
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert!(
        error.user_text.contains("Insufficient buying power."),
        "{error}"
    );
}

#[test]
fn an_order_cannot_be_edited() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let placed = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    let order = connection.order(&placed.order_id).expect("the order");
    let change = crate::model::orders::OrderChange {
        price: Some(d("49000")),
        ..Default::default()
    };
    for error in [
        connection.preview_edit(&order, &change).map(|_| ()),
        connection.amend(&order, &change).map(|_| ()),
    ] {
        assert_eq!(error.map_err(|e| e.kind), Err(ErrorKind::Unsupported));
    }
}

#[derive(Default)]
struct Reported(Mutex<Vec<String>>);

impl EventSink for Reported {
    fn event(&self, event: StreamEvent) {
        if let StreamEvent::Orders { orders, .. } = event {
            let mut reported = self.0.lock().unwrap();
            reported.extend(orders.into_iter().map(|o| format!("{:?}", o.status)));
        }
    }
}

#[test]
fn the_order_poll_reports_each_change_once() {
    let exchange = FakeRobinhood::start(true);
    let env = Env::default()
        .with_clock(Arc::new(SystemClock))
        .with_loopback_base_url(exchange.url())
        .with_stream_timing(StreamTiming::fast())
        .with_request_gap(Duration::from_millis(1));
    let connection = Robinhood.connect(&credentials(), &env).expect("connects");
    let placed = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    let reported = Arc::new(Reported::default());
    let mut stream = connection
        .open_stream(Arc::clone(&reported) as Arc<dyn EventSink>)
        .expect("a stream");
    let polls = || {
        exchange
            .requests()
            .iter()
            .filter(|r| r.query().contains("updated_at_start"))
            .count()
    };
    let wait_for_polls = |more: usize| {
        let (until, deadline) = (polls() + more, Instant::now() + Duration::from_secs(10));
        while polls() < until {
            assert!(Instant::now() < deadline, "the poll stopped");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait_for_polls(3);
    exchange.set_order(placed.order_id.as_str(), "FILLED", "0.001");
    wait_for_polls(4);
    stream.stop();
    assert_eq!(*reported.0.lock().unwrap(), ["Open", "Filled"]);
}

#[test]
fn a_cancel_that_cannot_go_on_does_not_send_the_rest() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let placed = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    let other = OrderId::new("00000000-0000-4000-8000-999999999999");
    // The first cancel is answered; then the key stops working.
    let first = connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .expect("a cancel");
    assert_eq!(first[0].outcome, CancelOutcome::Requested);
    exchange.with_state(|s| s.revoked = true);
    let sent = exchange.requests().len();
    let error = connection
        .cancel(&[placed.order_id.clone(), other])
        .expect_err("nothing was done");
    assert_eq!(error.kind, ErrorKind::Auth);
    assert_eq!(exchange.requests().len(), sent + 1, "one write, not two");
}

/// "Not listed" clears the record of an order, so it is only said of a list read whole.
#[test]
fn an_order_is_not_called_missing_while_a_row_of_the_list_cannot_be_read() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let client = ClientOrderId::new("c-1");

    // Ours, but unreadable.
    exchange.with_state(|s| s.odd_rows = vec![json!({"client_order_id": "c-1"})]);
    assert!(connection.find_by_client_id(&client, 0).is_err());
    // Unreadable, and it says nothing of whose it is.
    exchange.with_state(|s| s.odd_rows = vec![json!({"id": 7})]);
    assert!(connection.find_by_client_id(&client, 0).is_err());
    // Another order's, however odd: ours is still missing.
    exchange.with_state(|s| s.odd_rows = vec![json!({"client_order_id": "c-2"})]);
    assert!(
        connection
            .find_by_client_id(&client, 0)
            .expect("a lookup")
            .is_none()
    );
}

#[test]
fn a_partly_filled_order_stays_open_however_old_it_is() {
    for fee_tiers in [true, false] {
        let exchange = FakeRobinhood::start(fee_tiers);
        let connection = connect(&exchange);
        let placed = connection
            .place(
                &limit(Side::Buy, "0.001", "50000"),
                &ClientOrderId::new("c-1"),
            )
            .expect("placed");
        exchange.set_order(placed.order_id.as_str(), "OPEN", "0.0004");
        exchange.with_state(|s| {
            s.orders[0].created_ms -= 30 * 86_400_000;
            s.orders[0].updated_ms -= 8 * 86_400_000;
        });
        let open = connection.open_orders().expect("open");
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].filled_size, d("0.0004"));
    }
}

/// A key may place orders with fee tiers or without, and Robinhood does not say which.
#[test]
fn a_key_that_places_without_fee_tiers_previews_and_places_that_way() {
    let exchange = FakeRobinhood::start(true);
    exchange.with_state(|s| s.forbid_fee_tier_orders = true);
    let draft = limit(Side::Buy, "0.001", "50000");
    let refused = connect(&exchange)
        .place(&draft, &ClientOrderId::new("c-1"))
        .expect_err("not with fee tiers");
    assert_eq!(refused.kind, ErrorKind::Permission);
    assert!(refused.user_text.contains("without fee tiers"), "{refused}");

    let env = Env::default()
        .with_clock(Arc::new(SystemClock))
        .with_loopback_base_url(exchange.url())
        .with_request_gap(Duration::from_millis(1));
    let chosen = credentials().with(FIELD_ORDERS, ORDERS_WITHOUT_FEE_TIERS);
    let connection = Robinhood.connect(&chosen, &env).expect("connects");
    let before = used(&exchange, "/api/v2/crypto/trading/estimated_price/");
    let preview = connection.preview(&draft).expect("a preview");
    assert_eq!(preview.fees, None);
    connection
        .place(&draft, &ClientOrderId::new("c-2"))
        .expect("placed");
    assert_eq!(
        used(&exchange, "/api/v2/crypto/trading/estimated_price/"),
        before
    );
    assert_eq!(exchange.with_state(|s| s.orders.len()), 1);
}

#[test]
fn a_fill_on_a_later_page_of_orders_is_listed() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let first = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    connection
        .place(
            &limit(Side::Buy, "0.001", "40000"),
            &ClientOrderId::new("c-2"),
        )
        .expect("placed");
    exchange.set_order(first.order_id.as_str(), "FILLED", "0.001");
    // The newest order comes first, so the filled one is on the second page.
    exchange.with_state(|s| s.page_size = 1);
    let fills = connection
        .fills(&FillFilter::default(), None)
        .expect("fills");
    assert_eq!(fills.items.len(), 1);
    assert_eq!(fills.next_cursor, None);
}

#[test]
fn a_buy_has_to_cover_its_fee() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    // 9,950 of the 10,000 available, and 84.58 of fee on top.
    let preview = connection
        .preview(&market(Side::Buy, "0.199"))
        .expect("a preview");
    assert_eq!(preview.order_total, Some(d("10034.58")));
    assert!(!preview.is_acceptable(), "{:?}", preview.problems);
}

#[test]
fn a_preview_refuses_less_than_the_smallest_order_in_money() {
    let exchange = FakeRobinhood::start(true);
    let preview = connect(&exchange)
        .preview(&market(Side::Buy, "0.00001"))
        .expect("a preview");
    assert!(
        preview
            .problems
            .iter()
            .any(|p| p.text.contains("at least 1 USD")),
        "{:?}",
        preview.problems
    );
    // Without fee tiers the smallest order is a size, which the ticket's rules hold.
    let exchange = FakeRobinhood::start(false);
    let preview = connect(&exchange)
        .preview(&market(Side::Buy, "0.00001"))
        .expect("a preview");
    assert!(preview.problems.is_empty(), "{:?}", preview.problems);
}

#[test]
fn an_orders_fee_is_shared_by_what_each_execution_was_worth() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let placed = connection
        .place(&limit(Side::Buy, "2", "300"), &ClientOrderId::new("c-1"))
        .expect("placed");
    exchange.with_state(|s| {
        let order = &mut s.orders[0];
        for (price, time) in [
            ("100", "2026-12-19T10:00:00Z"),
            ("300", "2026-12-19T10:01:00Z"),
        ] {
            order
                .executions
                .push(json!({"effective_price": price, "quantity": "1", "timestamp": time}));
        }
        order.filled = d("2");
        order.state = "filled".to_owned();
    });
    let order = connection.order(&placed.order_id).expect("the order");
    let fills = connection
        .fills(&FillFilter::default(), None)
        .expect("fills");
    let mut fees: Vec<_> = fills.items.iter().map(|f| (f.price, f.fee)).collect();
    fees.sort();
    assert_eq!(fees[1].1, fees[0].1 * d("3"));
    assert_eq!(fees[0].1 + fees[1].1, order.fees);
}

#[test]
fn an_old_partly_filled_order_keeps_its_fee() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    let placed = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    exchange.set_order(placed.order_id.as_str(), "OPEN", "0.0004");
    exchange.with_state(|s| {
        s.orders[0].created_ms -= 30 * 86_400_000;
        s.orders[0].updated_ms -= 8 * 86_400_000;
    });
    let open = connection.open_orders().expect("open");
    assert_eq!(open[0].fees, d("0.17"));
}

#[test]
fn an_order_only_version_1_lists_is_found() {
    for fee_tiers in [true, false] {
        let exchange = FakeRobinhood::start(fee_tiers);
        let connection = connect(&exchange);
        let client = ClientOrderId::new("c-1");
        connection
            .place(&limit(Side::Buy, "0.001", "50000"), &client)
            .expect("placed");
        exchange.with_state(|s| s.hidden_from_v2 = true);
        let found = connection.find_by_client_id(&client, 0).expect("a lookup");
        assert!(found.is_some(), "fee tiers: {fee_tiers}");
    }
}

#[test]
fn a_sale_from_an_account_with_tax_withheld_is_warned_about() {
    let exchange = FakeRobinhood::start(true);
    exchange.with_state(|s| s.tax_withholding = true);
    let connection = connect(&exchange);
    let warned = |side| {
        connection
            .preview(&market(side, "0.001"))
            .expect("a preview")
            .warnings
            .iter()
            .any(|w| w.contains("tax"))
    };
    assert!(warned(Side::Sell));
    assert!(!warned(Side::Buy));
}

#[test]
fn prices_read_one_after_the_other_share_a_request() {
    let exchange = FakeRobinhood::start(true);
    let connection = connect(&exchange);
    for _ in 0..3 {
        connection.quote(&ProductId::new(MARKET)).expect("a price");
    }
    let asked = exchange
        .requests()
        .iter()
        .filter(|r| r.path().ends_with("/best_bid_ask/"))
        .count();
    assert_eq!(asked, 1);
}
