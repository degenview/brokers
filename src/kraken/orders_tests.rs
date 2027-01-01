//! Placing, previewing, cancelling, changing and reading orders against the fake exchange.

use std::collections::HashMap;
use std::time::Duration;

use rust_decimal::Decimal;

use super::Kraken;
use super::fake::{Fault, KrakenExchange, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, EditOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType, ProductId,
    Side, StopDirection, TimeInForce,
};

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &KrakenExchange) -> Box<dyn Connection> {
    Kraken
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(exchange.rest.url())
                .with_request_gap(Duration::from_millis(1)),
        )
        .expect("connect")
}

pub(super) fn limit_draft(size: &str, price: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTC/USD"),
        side: Side::Buy,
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

/// A client id as the shared layer makes them: a UUID.
fn cid(n: u32) -> ClientOrderId {
    ClientOrderId::new(format!("{n:08x}-1111-4222-8333-444444444444"))
}

fn place(connection: &dyn Connection, n: u32) -> OrderId {
    connection
        .place(&limit_draft("0.001", "90000.0"), &cid(n))
        .expect("placed")
        .order_id
}

fn form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.replace("%2E", ".")))
        .collect()
}

/// The form bodies sent to `path`, oldest first.
fn sent(exchange: &KrakenExchange, path: &str) -> Vec<HashMap<String, String>> {
    exchange
        .rest
        .server
        .requests()
        .iter()
        .filter(|r| r.path() == path)
        .map(|r| form(&r.body))
        .collect()
}

fn paths(exchange: &KrakenExchange) -> Vec<String> {
    exchange
        .rest
        .server
        .requests()
        .iter()
        .map(|r| r.path().to_owned())
        .collect()
}

#[test]
fn an_order_is_sent_once_with_the_confirmed_digits_and_our_id() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let draft = limit_draft("0.00100", "90000.10");
    let placed = connection.place(&draft, &cid(1)).unwrap();
    assert!(placed.order_id.as_str().starts_with("OFAKE"));
    assert_eq!(placed.product.as_str(), "BTC/USD");
    assert_eq!(placed.side, Side::Buy);

    let orders = sent(&exchange, "/0/private/AddOrder");
    assert_eq!(orders.len(), 1);
    let order = &orders[0];
    assert_eq!(order["pair"], "XBTUSD", "ordered under Kraken's own name");
    assert_eq!(order["type"], "buy");
    assert_eq!(order["ordertype"], "limit");
    assert_eq!(order["volume"], "0.00100", "the digits the user confirmed");
    assert_eq!(order["price"], "90000.10");
    assert_eq!(order["cl_ord_id"], cid(1).as_str());
    assert!(!order.contains_key("validate"));
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 1);
}

#[test]
fn a_clear_refusal_is_a_rejection_in_krakens_words_and_leaves_nothing() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| s.refuse_create = true);
    let error = connection
        .place(&limit_draft("0.001", "90000.0"), &cid(1))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert!(error.to_string().contains("Insufficient funds"), "{error}");
    assert_eq!(exchange.rest.with_state(|s| s.orders.len()), 0);
}

#[test]
fn anything_that_may_have_reached_kraken_is_an_unknown_outcome_and_sent_once() {
    for (name, setup) in [
        ("a lost reply", Setup::Drop),
        ("an HTTP 500", Setup::After(Fault::Status(500))),
        ("an HTTP 502", Setup::After(Fault::Status(502))),
        (
            "a service fault",
            Setup::After(Fault::Error("EService:Unavailable".to_owned())),
        ),
        (
            "a deadline",
            Setup::After(Fault::Error("EService:Deadline elapsed".to_owned())),
        ),
        (
            "an internal error",
            Setup::After(Fault::Error("EGeneral:Internal error:12".to_owned())),
        ),
        (
            "a string never seen",
            Setup::After(Fault::Error("EWhat:Is this".to_owned())),
        ),
        (
            "an HTTP 200 with nothing in it",
            Setup::After(Fault::Status(200)),
        ),
    ] {
        let exchange = KrakenExchange::start();
        let connection = connect(&exchange);
        exchange.rest.with_state(|s| match setup.clone() {
            Setup::Drop => s.drop_reply_after_create = true,
            Setup::After(fault) => s.fault_after_create = Some(fault),
        });
        let error = connection
            .place(&limit_draft("0.001", "90000.0"), &cid(1))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{name}: {error:?}");
        assert_eq!(
            exchange.rest.with_state(|s| s.order_posts),
            1,
            "{name}: never repeated"
        );
    }
}

#[derive(Clone)]
enum Setup {
    Drop,
    After(Fault),
}

#[test]
fn a_fault_before_the_order_is_handled_is_also_not_a_refusal() {
    // The fault answers the write itself, doing nothing: still unknown, because nothing says so.
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| {
        s.fault_for_next_write = Some(Fault::Error("EService:Busy".to_owned()));
    });
    let error = connection
        .place(&limit_draft("0.001", "90000.0"), &cid(1))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 1);
}

#[test]
fn an_id_that_is_already_in_use_is_looked_up_not_refused() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    place(connection.as_ref(), 7);
    let error = connection
        .place(&limit_draft("0.001", "90000.0"), &cid(7))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{error:?}");
    // Two orders were not made, and the one that exists can be found by the id.
    assert_eq!(exchange.rest.with_state(|s| s.orders.len()), 1);
    let found = connection.find_by_client_id(&cid(7), 0).unwrap().unwrap();
    assert_eq!(found.status, OrderStatus::Open);
}

#[test]
fn an_id_kraken_would_not_take_is_never_sent() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    for bad in [
        "",
        "has a space",
        "x&nonce=1",
        "this-is-longer-than-eighteen",
    ] {
        let error = connection
            .place(&limit_draft("0.001", "90000.0"), &ClientOrderId::new(bad))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{bad:?}");
    }
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 0);
}

#[test]
fn a_rate_limit_is_not_retried_for_an_order() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| s.rate_limit_next = 1);
    let error = connection
        .place(&limit_draft("0.001", "90000.0"), &cid(1))
        .unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::RateLimited { .. }),
        "{error:?}"
    );
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 1);
    assert_eq!(exchange.rest.with_state(|s| s.orders.len()), 0);
}

#[test]
fn a_preview_validates_the_order_without_placing_it_and_estimates_from_the_book() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let preview = connection
        .preview(&limit_draft("0.002", "90000.0"))
        .unwrap();
    assert!(preview.problems.is_empty());
    let validated = sent(&exchange, "/0/private/AddOrder");
    assert_eq!(validated.len(), 1);
    assert_eq!(validated[0]["validate"], "true");
    assert!(
        !validated[0].contains_key("cl_ord_id"),
        "a check has no id to reuse"
    );
    assert_eq!(exchange.rest.with_state(|s| s.orders.len()), 0);
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 0);
    // The figures are the book's and the fee schedule's: 0.002 at 90000 is 180, a resting buy
    // (below the 90000.5 ask) pays the maker rate of 0.25%.
    assert_eq!(preview.best_bid, Some(d("89999.5")));
    assert_eq!(preview.best_ask, Some(d("90000.5")));
    assert_eq!(preview.quote_size, Some(d("180")));
    assert_eq!(preview.fees, Some(d("0.45")));
    assert_eq!(preview.order_total, Some(d("180.45")));
}

#[test]
fn a_preview_says_why_kraken_would_refuse_and_a_fault_is_an_error_not_a_pass() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let preview = connection
        .preview(&limit_draft("99999", "90000.0"))
        .unwrap();
    assert_eq!(preview.problems.len(), 1);
    assert!(preview.problems[0].text.contains("Insufficient funds"));
    assert_eq!(
        preview.problems[0].code.as_deref(),
        Some("EOrder:Insufficient funds")
    );
    assert!(!preview.is_acceptable());

    exchange.rest.with_state(|s| {
        s.fault_for_next_write = None;
    });
    exchange.rest.with_state(|s| s.rate_limit_next = 1);
    let error = connection
        .preview(&limit_draft("0.001", "90000.0"))
        .unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::RateLimited { .. }),
        "{error:?}"
    );
}

#[test]
fn market_stop_and_post_only_orders_use_krakens_own_types() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let market = OrderDraft {
        product: ProductId::new("BTC/USD"),
        side: Side::Sell,
        kind: OrderKind::Market {
            size: OrderSize::Base(d("0.5")),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    connection.place(&market, &cid(1)).unwrap();
    let stop = OrderDraft {
        product: ProductId::new("BTC/USD"),
        side: Side::Sell,
        kind: OrderKind::StopLimit {
            base_size: d("0.5"),
            stop_price: d("85000.0"),
            limit_price: d("84900.0"),
            direction: StopDirection::Down,
            tif: TimeInForce::GoodTilCancelled,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    connection.place(&stop, &cid(2)).unwrap();
    let post = OrderDraft {
        kind: OrderKind::Limit {
            base_size: d("0.5"),
            price: d("80000.0"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: true,
        },
        ..market.clone()
    };
    connection.place(&post, &cid(3)).unwrap();
    let orders = sent(&exchange, "/0/private/AddOrder");
    assert_eq!(orders[0]["ordertype"], "market");
    assert!(!orders[0].contains_key("price"));
    assert_eq!(orders[1]["ordertype"], "stop-loss-limit");
    assert_eq!(orders[1]["price"], "85000.0");
    assert_eq!(orders[1]["price2"], "84900.0");
    assert_eq!(orders[2]["oflags"], "post");

    // A spend-sized market buy cannot be asked for, and nothing is sent for it.
    let spend = OrderDraft {
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d("25")),
        },
        ..market
    };
    let error = connection.place(&spend, &cid(4)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 3);
}

#[test]
fn a_cancel_names_the_order_and_is_a_request_not_a_cancellation() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    let cancels = sent(&exchange, "/0/private/CancelOrder");
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0]["txid"], id.as_str());
}

#[test]
fn a_cancel_of_an_order_that_is_not_open_says_what_became_of_it() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let filled = place(connection.as_ref(), 1);
    exchange.rest.set_order(filled.as_str(), "FILLED", "0.001");
    let cancelled = place(connection.as_ref(), 2);
    exchange
        .rest
        .set_order(cancelled.as_str(), "CANCELLED", "0");
    let results = connection
        .cancel(&[filled, cancelled, OrderId::new("OUNKNW-NOTHE-RECARD")])
        .unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);
    assert_eq!(results[1].outcome, CancelOutcome::NotFound);
    assert_eq!(results[2].outcome, CancelOutcome::NotFound);
    // An id that cannot be one of Kraken's is not sent at all.
    let before = sent(&exchange, "/0/private/CancelOrder").len();
    let results = connection.cancel(&[OrderId::new("x&txid=OTHER")]).unwrap();
    assert!(matches!(results[0].outcome, CancelOutcome::Rejected(_)));
    assert_eq!(sent(&exchange, "/0/private/CancelOrder").len(), before);
}

#[test]
fn a_cancel_that_may_have_gone_through_is_unknown_and_a_dead_key_stops_the_rest() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let first = place(connection.as_ref(), 1);
    let second = place(connection.as_ref(), 2);
    exchange.rest.with_state(|s| {
        s.fault_for_next_write = Some(Fault::Error("EService:Unavailable".to_owned()));
    });
    let results = connection.cancel(&[first.clone(), second.clone()]).unwrap();
    assert!(
        matches!(results[0].outcome, CancelOutcome::Unknown(_)),
        "{results:?}"
    );
    // The second is tried on its own account: the fault was about one request.
    assert_eq!(results[1].outcome, CancelOutcome::Requested);

    exchange.rest.with_state(|s| s.revoked = true);
    let error = connection.cancel(&[second]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
}

#[test]
fn an_open_limit_order_is_changed_in_place_with_only_what_differs() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    let order = connection.order(&id).unwrap();
    let change = OrderChange {
        price: Some(d("89000.0")),
        size: Some(d("0.002")),
        stop_price: None,
    };
    assert_eq!(
        connection.amend(&order, &change).unwrap(),
        EditOutcome::Native
    );
    let amends = sent(&exchange, "/0/private/AmendOrder");
    assert_eq!(amends.len(), 1);
    assert_eq!(amends[0]["txid"], id.as_str());
    assert_eq!(amends[0]["limit_price"], "89000.0");
    assert_eq!(amends[0]["order_qty"], "0.002", "the new total size");
    assert!(!amends[0].contains_key("post_only"));
    // The same order, changed: no cancel and no new order were involved.
    let all = paths(&exchange);
    assert!(!all.iter().any(|p| p.ends_with("CancelOrder")));
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 1);
    let after = connection.order(&id).unwrap();
    assert_eq!(after.id, id);
    assert_eq!(after.limit_price, Some(d("89000.0")));

    // A price alone sends no size.
    let only_price = OrderChange {
        price: Some(d("88000.0")),
        ..OrderChange::default()
    };
    connection.amend(&after, &only_price).unwrap();
    let amends = sent(&exchange, "/0/private/AmendOrder");
    assert!(!amends[1].contains_key("order_qty"));
}

#[test]
fn a_post_only_order_stays_post_only_when_changed() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let draft = OrderDraft {
        kind: OrderKind::Limit {
            base_size: d("0.001"),
            price: d("80000.0"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: true,
        },
        ..limit_draft("0.001", "80000.0")
    };
    let id = connection.place(&draft, &cid(1)).unwrap().order_id;
    let order = connection.order(&id).unwrap();
    assert!(order.post_only);
    let change = OrderChange {
        price: Some(d("80100.0")),
        ..OrderChange::default()
    };
    connection.amend(&order, &change).unwrap();
    assert_eq!(
        sent(&exchange, "/0/private/AmendOrder")[0]["post_only"],
        "true"
    );
}

#[test]
fn only_a_real_change_to_a_limit_order_is_sent() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    let order = connection.order(&id).unwrap();
    // Nothing to change, or already so.
    for change in [
        OrderChange::default(),
        OrderChange {
            price: Some(d("90000.0")),
            size: Some(d("0.001")),
            stop_price: None,
        },
    ] {
        assert_eq!(
            connection.amend(&order, &change).unwrap_err().kind,
            ErrorKind::Invalid
        );
    }
    // A limit order has no stop price.
    let stop = OrderChange {
        stop_price: Some(d("1")),
        ..OrderChange::default()
    };
    assert_eq!(
        connection.amend(&order, &stop).unwrap_err().kind,
        ErrorKind::Invalid
    );
    // Other kinds of order are cancelled and placed again by the user, never here.
    let mut market = order.clone();
    market.order_type = OrderType::StopLimit;
    let change = OrderChange {
        price: Some(d("89000.0")),
        ..OrderChange::default()
    };
    assert_eq!(
        connection.amend(&market, &change).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(
        connection.preview_edit(&market, &change).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert!(sent(&exchange, "/0/private/AmendOrder").is_empty());
}

#[test]
fn an_edit_that_kraken_refuses_is_an_error_and_never_a_cancel_and_a_new_order() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    let order = connection.order(&id).unwrap();
    exchange.rest.set_order(id.as_str(), "FILLED", "0.001");
    let change = OrderChange {
        price: Some(d("89000.0")),
        ..OrderChange::default()
    };
    let error = connection.amend(&order, &change).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound, "{error:?}");
    assert!(!paths(&exchange).iter().any(|p| p.ends_with("CancelOrder")));
    assert_eq!(exchange.rest.with_state(|s| s.order_posts), 1);
}

#[test]
fn an_edit_preview_checks_the_market_rules_here_and_sends_nothing() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    let order = connection.order(&id).unwrap();
    let writes_before = exchange.rest.with_state(|s| s.requests_seen.len());
    let good = connection
        .preview_edit(
            &order,
            &OrderChange {
                price: Some(d("89000.0")),
                size: Some(d("0.002")),
                stop_price: None,
            },
        )
        .unwrap();
    assert!(good.is_acceptable());
    assert_eq!(good.quote_size, Some(d("178")));
    assert_eq!(good.base_size, Some(d("0.002")));
    assert!(
        good.base.is_none(),
        "the runtime stamps the order it was worked out for"
    );
    let bad = connection
        .preview_edit(
            &order,
            &OrderChange {
                price: Some(d("89000.05")),
                size: Some(d("0.000000001")),
                stop_price: None,
            },
        )
        .unwrap();
    let codes: Vec<_> = bad.problems.iter().filter_map(|p| p.code.clone()).collect();
    assert!(
        codes.contains(&"PRICE_OFF_INCREMENT".to_owned()),
        "{codes:?}"
    );
    assert!(
        codes.contains(&"SIZE_OFF_INCREMENT".to_owned()),
        "{codes:?}"
    );
    assert!(
        codes.contains(&"SIZE_BELOW_MINIMUM".to_owned()),
        "{codes:?}"
    );
    // Reads only: no order was written, changed or checked.
    let seen = exchange.rest.with_state(|s| s.requests_seen.clone());
    assert!(
        seen[writes_before..].iter().all(|r| !r.contains("AddOrder")
            && !r.contains("AmendOrder")
            && !r.contains("CancelOrder")),
        "{seen:?}"
    );
}

#[test]
fn an_edit_below_what_has_filled_is_a_problem_because_kraken_would_cancel_the_rest() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    exchange.rest.set_order(id.as_str(), "OPEN", "0.0008");
    let order = connection.order(&id).unwrap();
    let preview = connection
        .preview_edit(
            &order,
            &OrderChange {
                size: Some(d("0.0005")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    assert!(
        preview
            .problems
            .iter()
            .any(|p| p.code.as_deref() == Some("SIZE_BELOW_FILLED"))
    );
}

#[test]
fn one_order_is_read_by_its_id_and_a_missing_one_is_not_found() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    let order = connection.order(&id).unwrap();
    assert_eq!(order.id, id);
    assert_eq!(
        order.product.as_str(),
        "BTC/USD",
        "XBTUSD is read as the market it is"
    );
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.limit_price, Some(d("90000.0")));
    assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
    assert_eq!(order.client_id, Some(cid(1)));
    assert!(order.created_ms.is_some());
    assert_eq!(
        connection
            .order(&OrderId::new("ONOSUC-HORDE-RXXXXX"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        connection
            .order(&OrderId::new("not an id"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn open_orders_exclude_finished_ones() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let open = place(connection.as_ref(), 1);
    let filled = place(connection.as_ref(), 2);
    exchange.rest.set_order(filled.as_str(), "FILLED", "0.001");
    let listed = connection.open_orders().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, open);
    assert_eq!(listed[0].product.as_str(), "BTC/USD");
}

#[test]
fn history_is_paged_newest_first_without_losing_or_repeating_an_order() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let mut ids = Vec::new();
    for n in 1..=5 {
        let id = place(connection.as_ref(), n);
        exchange.rest.set_order(
            id.as_str(),
            if n % 2 == 0 { "CANCELLED" } else { "FILLED" },
            if n % 2 == 0 { "0" } else { "0.001" },
        );
        ids.push(id);
        // Kraken stamps times in whole milliseconds here; keep them apart.
        std::thread::sleep(Duration::from_millis(3));
    }
    let filter = HistoryFilter {
        limit: 2,
        ..HistoryFilter::default()
    };
    let mut seen: Vec<OrderId> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..5 {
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
    assert!(cursor.is_none(), "the end is reached");
    let mut expected: Vec<OrderId> = ids.clone();
    expected.reverse();
    assert_eq!(seen, expected, "newest first, each once");

    // A status filter is applied to what Kraken lists.
    let filled_only = HistoryFilter {
        statuses: vec![OrderStatus::Filled],
        limit: 10,
        ..HistoryFilter::default()
    };
    let page = connection.order_history(&filled_only, None).unwrap();
    assert_eq!(page.items.len(), 3);
    assert!(page.items.iter().all(|o| o.status == OrderStatus::Filled));
    let other_market = HistoryFilter {
        product: Some(ProductId::new("ETH/EUR")),
        limit: 10,
        ..HistoryFilter::default()
    };
    assert!(
        connection
            .order_history(&other_market, None)
            .unwrap()
            .items
            .is_empty()
    );
}

#[test]
fn fills_are_newest_first_with_fees_in_the_quote_asset_and_one_orders_are_its_own() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let first = place(connection.as_ref(), 1);
    exchange.rest.set_order(first.as_str(), "OPEN", "0.0004");
    exchange.rest.set_order(first.as_str(), "FILLED", "0.001");
    let second = place(connection.as_ref(), 2);
    exchange.rest.set_order(second.as_str(), "FILLED", "0.001");

    let page = connection
        .fills(
            &FillFilter {
                limit: 10,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(page.items.len(), 3);
    assert!(page.items.windows(2).all(|w| w[0].time_ms >= w[1].time_ms));
    let fill = &page.items[0];
    assert_eq!(fill.product.as_str(), "BTC/USD");
    assert_eq!(fill.side, Side::Buy);
    assert_eq!(fill.price, d("90000.0"));
    assert!(fill.fee > Decimal::ZERO);
    assert_eq!(fill.liquidity, Some(crate::model::types::Liquidity::Maker));
    let history = sent(&exchange, "/0/private/TradesHistory");
    assert_eq!(history[0]["with_cursor"], "true");

    // One order's trades come from the order's own list of them.
    let mine = connection
        .fills(
            &FillFilter {
                order: Some(first.clone()),
                limit: 10,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(mine.items.len(), 2);
    assert!(mine.items.iter().all(|f| f.order_id == first));
    let queried = sent(&exchange, "/0/private/QueryOrders");
    assert!(
        queried
            .iter()
            .any(|q| q.get("trades").is_some_and(|t| t == "true"))
    );
    assert_eq!(sent(&exchange, "/0/private/QueryTrades").len(), 1);

    // A named market is asked for under Kraken's name for it.
    let btc = connection
        .fills(
            &FillFilter {
                product: Some(ProductId::new("BTC/USD")),
                limit: 10,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(btc.items.len(), 3);
    assert_eq!(
        sent(&exchange, "/0/private/TradesHistory").last().unwrap()["pair"],
        "XBTUSD"
    );
}

#[test]
fn an_order_is_found_by_the_id_we_chose_open_or_closed() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let open = place(connection.as_ref(), 1);
    let done = place(connection.as_ref(), 2);
    exchange.rest.set_order(done.as_str(), "FILLED", "0.001");
    assert_eq!(
        connection
            .find_by_client_id(&cid(1), 0)
            .unwrap()
            .unwrap()
            .id,
        open
    );
    let found = connection.find_by_client_id(&cid(2), 0).unwrap().unwrap();
    assert_eq!(found.id, done);
    assert_eq!(found.status, OrderStatus::Filled);
    assert!(connection.find_by_client_id(&cid(3), 0).unwrap().is_none());
    // Both lists were asked, the closed one only when the open one lacked it.
    let opens = sent(&exchange, "/0/private/OpenOrders");
    assert_eq!(opens.last().unwrap()["cl_ord_id"], cid(3).as_str());
    assert_eq!(sent(&exchange, "/0/private/ClosedOrders").len(), 2);
}

/// The computer's clock runs ten minutes ahead: the order filled before the time from which it is
/// looked for, by that clock. "Not found" would tell the user that it was never placed.
#[test]
fn a_filled_order_is_found_with_a_clock_that_is_wrong() {
    use crate::adapter::Clock as _;
    use crate::testing::conformance::Exchange as _;
    const AHEAD: i64 = 600_000;
    for set_after_connecting in [false, true] {
        let exchange = KrakenExchange::start();
        let clock = std::sync::Arc::new(crate::testing::ManualClock::new(0));
        if !set_after_connecting {
            clock.set_ahead(AHEAD);
        }
        let env = exchange.env(clock.clone());
        let connection = Kraken.connect(&credentials(), &env).expect("connect");
        if set_after_connecting {
            clock.set_ahead(AHEAD);
        }
        let done = place(connection.as_ref(), 1);
        exchange.rest.set_order(done.as_str(), "FILLED", "0.001");
        let found = connection
            .find_by_client_id(&cid(1), clock.now_ms() - 60_000)
            .unwrap();
        assert_eq!(found.map(|order| order.id), Some(done));
    }
}

#[test]
fn a_lookup_that_fails_is_an_error_not_an_absence() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    place(connection.as_ref(), 1);
    exchange.rest.with_state(|s| s.rate_limit_next = 1);
    assert!(connection.find_by_client_id(&cid(1), 0).is_err());
    // A lookup whose second list fails does not say "no such order" either.
    let unreadable = super::mapping::client_id_matches("", "x");
    assert!(!unreadable);
    exchange.rest.with_state(|s| s.revoked = true);
    assert_eq!(
        connection.find_by_client_id(&cid(9), 0).unwrap_err().kind,
        ErrorKind::Auth
    );
}

#[test]
fn a_client_id_is_found_however_kraken_writes_it_back() {
    // The id is listed without its dashes and in capitals.
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), 1);
    exchange.rest.with_state(|s| {
        s.orders[0].cl_ord_id = s.orders[0].cl_ord_id.replace('-', "").to_uppercase();
    });
    // The fake filters by exact text, as a server that ignores the filter would not: read it from
    // the open list instead.
    let listed = connection.open_orders().unwrap();
    assert_eq!(listed[0].id, id);
    assert_eq!(
        listed[0].client_id,
        Some(cid(1)),
        "put into the form we send"
    );
}

/// A ticket typed with the largest numbers a `Decimal` holds must come back as an error or a
/// preview without an estimate, never as a panic on the connection's thread.
#[test]
fn a_preview_of_absurd_figures_does_not_panic() {
    let exchange = KrakenExchange::start();
    let connection = connect(&exchange);
    let max = "79228162514264337593543950335";
    let tiny = "0.00000001";
    for (size, price) in [(max, max), (max, tiny), (tiny, max), ("2", max), (max, "2")] {
        let _ = connection.preview(&limit_draft(size, price));
    }
    let market_quote = OrderDraft {
        product: ProductId::new("BTC/USD"),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d(max)),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let _ = connection.preview(&market_quote);
}
