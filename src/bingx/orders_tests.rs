//! Placing, cancelling and reading orders and trades against the fake exchange.

use super::Bingx;
use super::fake::{FakeBingx, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, FillFilter, HistoryFilter};
use crate::model::types::{
    ClientOrderId, Liquidity, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType,
    ProductId, Side, TimeInForce,
};

const CLIENT: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
const WIRE_CLIENT: &str = "0f8fad5b_d9cb_469f_a165_70867728950e";
const ORDER: &str = "/openApi/spot/v1/trade/order";

fn connect(fake: &FakeBingx) -> Box<dyn Connection> {
    Bingx
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(fake.url())
                .with_request_gap(std::time::Duration::from_millis(1)),
        )
        .expect("connect")
}

fn d(text: &str) -> rust_decimal::Decimal {
    text.parse().unwrap()
}

fn limit(side: Side, price: &str, size: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTC-USDT"),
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

fn place(connection: &dyn Connection, client: &str) -> OrderId {
    connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new(client),
        )
        .expect("place")
        .order_id
}

/// The form body of every request to `path`, as name and value pairs in the order sent.
fn forms(fake: &FakeBingx, path: &str) -> Vec<Vec<(String, String)>> {
    fake.server
        .requests()
        .into_iter()
        .filter(|r| r.path() == path)
        .map(|r| {
            r.body
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect()
        })
        .collect()
}

fn field<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    form.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn client_ids(connection: &dyn Connection) -> Vec<Option<String>> {
    connection
        .open_orders()
        .unwrap()
        .into_iter()
        .map(|o| o.client_id.map(|id| id.as_str().to_owned()))
        .collect()
}

#[test]
fn a_limit_order_goes_out_once_with_the_confirmed_digits_and_our_id() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let placed = connection
        .place(
            &limit(Side::Buy, "90000.10", "0.00100"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap();
    // An order's number is past 2^53 and keeps every digit.
    assert_eq!(placed.order_id.as_str(), "BTC-USDT:1797949790285000001");
    assert_eq!(placed.side, Side::Buy);
    let sent = forms(&fake, ORDER);
    assert_eq!(sent.len(), 1);
    let form = &sent[0];
    assert_eq!(field(form, "symbol"), Some("BTC-USDT"));
    assert_eq!(field(form, "side"), Some("BUY"));
    assert_eq!(field(form, "type"), Some("LIMIT"));
    assert_eq!(field(form, "quantity"), Some("0.00100"));
    assert_eq!(field(form, "price"), Some("90000.10"));
    assert_eq!(field(form, "timeInForce"), Some("GTC"));
    // BingX takes no dash in a client id: the dashes go out as underscores.
    assert_eq!(field(form, "newClientOrderId"), Some(WIRE_CLIENT));
    // The parameters are sorted and the signature is last: the fake checked the signature itself.
    let names: Vec<&str> = form.iter().map(|(name, _)| name.as_str()).collect();
    let mut sorted = names[..names.len() - 1].to_vec();
    sorted.sort_unstable();
    assert_eq!(names[..names.len() - 1], sorted[..]);
    assert_eq!(names.last(), Some(&"signature"));
    let request = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == ORDER)
        .unwrap();
    assert_eq!(
        request.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert!(request.query().is_empty(), "{}", request.target);

    // Read back, the id has its dashes again.
    let order = connection.order(&placed.order_id).unwrap();
    assert_eq!(order.client_id.unwrap().as_str(), CLIENT);
    assert_eq!(order.limit_price, Some(d("90000.10")));
    assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.order_type, OrderType::Limit);
}

#[test]
fn market_orders_are_an_amount_to_spend_or_a_quantity_to_sell() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let buy = OrderDraft {
        product: ProductId::new("BTC-USDT"),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d("50")),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let placed = connection
        .place(&buy, &ClientOrderId::new("m_buy"))
        .unwrap();
    let sent = forms(&fake, ORDER).pop().unwrap();
    assert_eq!(field(&sent, "type"), Some("MARKET"));
    assert_eq!(field(&sent, "quoteOrderQty"), Some("50"));
    assert_eq!(field(&sent, "quantity"), None);
    assert_eq!(field(&sent, "price"), None);
    let order = connection.order(&placed.order_id).unwrap();
    assert_eq!(order.size, Some(OrderSize::Quote(d("50"))));
    let sell = OrderDraft {
        side: Side::Sell,
        kind: OrderKind::Market {
            size: OrderSize::Base(d("0.001")),
        },
        ..buy.clone()
    };
    connection
        .place(&sell, &ClientOrderId::new("m_sell"))
        .unwrap();
    let sent = forms(&fake, ORDER).pop().unwrap();
    assert_eq!(field(&sent, "quantity"), Some("0.001"));
    // A market buy by quantity is never sent.
    let by_quantity = OrderDraft {
        kind: OrderKind::Market {
            size: OrderSize::Base(d("0.001")),
        },
        ..buy
    };
    let before = fake.posts_to_create();
    let error = connection
        .place(&by_quantity, &ClientOrderId::new("m_qty"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert_eq!(fake.posts_to_create(), before);
}

#[test]
fn an_id_bingx_would_not_take_is_not_sent() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    for bad in ["has space", "a-b", "", "ü"] {
        let error = connection
            .place(
                &limit(Side::Buy, "90000.00", "0.001"),
                &ClientOrderId::new(bad),
            )
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{bad:?}");
    }
    assert_eq!(fake.posts_to_create(), 0);
}

#[test]
fn a_refusal_the_exchange_names_is_a_refusal_and_creates_nothing() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.refuse_create = true);
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert!(
        error.to_string().contains("Insufficient balance"),
        "{error}"
    );
    assert_eq!(fake.with_state(|s| s.orders.len()), 0);
    // A price off the market's step is BingX's 100400: also a refusal.
    let error = connection
        .place(
            &limit(Side::Buy, "90000.005", "0.001"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
}

#[test]
fn a_write_that_did_not_finish_is_never_called_a_refusal_and_never_repeated() {
    // A lost reply, a 500 after the order was made, a 502 with nothing made, and a reply that is
    // not JSON: each may have placed the order.
    type Arrange = fn(&FakeBingx);
    let cases: [(&str, Arrange); 3] = [
        ("a lost reply", |fake| {
            fake.with_state(|s| s.drop_reply_after_create = true);
        }),
        ("a 500 after it was made", |fake| {
            fake.with_state(|s| s.status_after_create = Some(500));
        }),
        ("a 502 before it was made", |fake| {
            fake.with_state(|s| s.status_for_next_write = Some(502));
        }),
    ];
    for (name, arrange) in cases {
        let fake = FakeBingx::start();
        let connection = connect(&fake);
        arrange(&fake);
        let error = connection
            .place(
                &limit(Side::Buy, "90000.00", "0.001"),
                &ClientOrderId::new(CLIENT),
            )
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{name}: {error:?}");
        assert_eq!(fake.posts_to_create(), 1, "{name}: sent once");
    }
}

#[test]
fn an_answer_that_names_no_order_is_not_called_a_success() {
    let server = crate::testing::mock::MockServer::start(|request| {
        let ok = |data: &str| {
            crate::testing::mock::Reply::json(
                200,
                format!(r#"{{"code":0,"msg":"","data":{data}}}"#),
            )
        };
        match request.path() {
            "/openApi/swap/v2/server/time" => ok(r#"{"serverTime":1700000000000}"#),
            "/openApi/account/v1/uid" => ok(r#"{"uid":"7"}"#),
            "/openApi/spot/v1/account/balance" => ok(r#"{"balances":[]}"#),
            "/openApi/v1/account/apiPermissions" => {
                crate::testing::mock::Reply::json(200, r#"{"apiKey":"x","permissions":[1,2]}"#)
            }
            ORDER => ok("{}"),
            _ => crate::testing::mock::Reply::json(404, ""),
        }
    });
    let connection = Bingx
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(server.url.clone())
                .with_request_gap(std::time::Duration::from_millis(1)),
        )
        .unwrap();
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
}

#[test]
fn a_lost_reply_is_found_again_by_the_id_we_chose() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.drop_reply_after_create = true);
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    let client = ClientOrderId::new(CLIENT);
    // With the market known, the order is asked for by its id.
    let found = connection
        .find_submission(&client, &ProductId::new("BTC-USDT"), 0)
        .unwrap()
        .expect("the order exists");
    assert_eq!(found.client_id.as_ref(), Some(&client));
    assert_eq!(found.status, OrderStatus::Open);
    let queries = fake
        .server
        .requests()
        .into_iter()
        .filter(|r| r.path() == "/openApi/spot/v1/trade/query")
        .count();
    assert_eq!(queries, 1);
    // Without it, the open orders are read.
    let found = connection.find_by_client_id(&client, 0).unwrap();
    assert_eq!(found.map(|o| o.id), Some(found_id(connection.as_ref())));
    assert_eq!(fake.posts_to_create(), 1, "looking sends nothing");
}

fn found_id(connection: &dyn Connection) -> OrderId {
    connection.open_orders().unwrap().remove(0).id
}

#[test]
fn an_order_that_already_finished_is_found_in_the_history() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let client = ClientOrderId::new(CLIENT);
    let found = connection
        .find_by_client_id(&client, 0)
        .unwrap()
        .expect("in the history");
    assert_eq!(found.status, OrderStatus::Filled);
    assert_eq!(found.id, id);
}

#[test]
fn an_order_that_does_not_exist_is_none_only_when_every_list_says_so() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    place(connection.as_ref(), CLIENT);
    let other = ClientOrderId::new("11111111-2222-3333-4444-555555555555");
    // Asked by id, BingX says "not there" (100404): the lists are read before that is believed.
    assert!(
        connection
            .find_submission(&other, &ProductId::new("BTC-USDT"), 0)
            .unwrap()
            .is_none()
    );
    assert!(connection.find_by_client_id(&other, 0).unwrap().is_none());
    // A list that came back without its orders is not "no orders".
    fake.with_state(|s| s.omit_lists = vec!["/openApi/spot/v1/trade/openOrders".to_owned()]);
    assert!(connection.find_by_client_id(&other, 0).is_err());
    assert!(connection.open_orders().is_err());
    // An id that cannot be BingX's is not looked for at all.
    let before = fake.server.request_count();
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("not an id"), 0)
            .unwrap()
            .is_none()
    );
    assert_eq!(fake.server.request_count(), before);
}

#[test]
fn a_cancel_is_a_request_and_the_order_says_when_it_is_done() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    let sent = forms(&fake, "/openApi/spot/v1/trade/cancel");
    assert_eq!(field(&sent[0], "symbol"), Some("BTC-USDT"));
    assert_eq!(field(&sent[0], "orderId"), Some("1797949790285000001"));
    assert_eq!(
        connection.order(&id).unwrap().status,
        OrderStatus::Cancelled
    );
    assert!(connection.open_orders().unwrap().is_empty());
}

#[test]
fn a_cancel_that_finds_nothing_open_says_what_became_of_the_order() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let filled = place(connection.as_ref(), "a_1");
    fake.set_order(filled.as_str(), "FILLED", "0.001");
    let cancelled = place(connection.as_ref(), "a_2");
    connection.cancel(std::slice::from_ref(&cancelled)).unwrap();
    // Neither is open, so BingX answers "not there" (100404) to both.
    let results = connection.cancel(&[filled, cancelled]).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);
    assert_eq!(results[1].outcome, CancelOutcome::NotFound);
    // An order BingX never listed is not asked about.
    let before = fake.server.request_count();
    let results = connection.cancel(&[OrderId::new("nonsense")]).unwrap();
    assert!(matches!(results[0].outcome, CancelOutcome::Rejected(_)));
    assert_eq!(fake.server.request_count(), before);
    let unknown = connection.cancel(&[OrderId::new("BTC-USDT:42")]).unwrap();
    assert_eq!(unknown[0].outcome, CancelOutcome::NotFound);
}

#[test]
fn a_cancel_whose_answer_was_lost_is_unknown_not_done() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    fake.with_state(|s| s.status_for_next_write = Some(502));
    let results = connection.cancel(&[id]).unwrap();
    assert!(matches!(results[0].outcome, CancelOutcome::Unknown(_)));
}

#[test]
fn open_orders_are_listed_for_every_market_at_once() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    place(connection.as_ref(), "a_1");
    place(connection.as_ref(), "a_2");
    assert_eq!(
        client_ids(connection.as_ref()),
        [Some("a_1".to_owned()), Some("a_2".to_owned())]
    );
    let listed = fake
        .server
        .requests()
        .into_iter()
        .filter(|r| r.path() == "/openApi/spot/v1/trade/openOrders")
        .collect::<Vec<_>>();
    assert!(listed.iter().all(|r| !r.query().contains("symbol=")));
}

#[test]
fn history_is_read_page_by_page_newest_first() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let mut ids = Vec::new();
    for n in 0..5 {
        let id = place(connection.as_ref(), &format!("h_{n}"));
        connection.cancel(std::slice::from_ref(&id)).unwrap();
        ids.push(id);
    }
    let filter = HistoryFilter {
        limit: 2,
        ..HistoryFilter::default()
    };
    let first = connection.order_history(&filter, None).unwrap();
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.items[0].id, ids[4]);
    let second = connection
        .order_history(&filter, first.next_cursor.as_deref())
        .unwrap();
    assert_eq!(second.items.len(), 2);
    assert_eq!(second.items[0].id, ids[2]);
    let third = connection
        .order_history(&filter, second.next_cursor.as_deref())
        .unwrap();
    assert_eq!(third.items.len(), 1);
    assert_eq!(third.next_cursor, None);
    // A marker that is not ours is refused, not read as the first page.
    let error = connection
        .order_history(&filter, Some("{\"x\":1}"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
}

#[test]
fn history_can_be_asked_for_one_status_and_never_holds_open_orders() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let filled = place(connection.as_ref(), "s_1");
    fake.set_order(filled.as_str(), "FILLED", "0.001");
    let cancelled = place(connection.as_ref(), "s_2");
    connection.cancel(std::slice::from_ref(&cancelled)).unwrap();
    place(connection.as_ref(), "s_3");
    let only = |status| HistoryFilter {
        statuses: vec![status],
        ..HistoryFilter::default()
    };
    let page = connection
        .order_history(&only(OrderStatus::Filled), None)
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, filled);
    let sent = fake
        .server
        .requests()
        .into_iter()
        .rfind(|r| r.path() == "/openApi/spot/v1/trade/historyOrders")
        .unwrap();
    assert!(sent.query().contains("status=FILLED"), "{}", sent.target);
    let page = connection
        .order_history(&only(OrderStatus::Cancelled), None)
        .unwrap();
    assert_eq!(page.items[0].id, cancelled);
    // History holds finished orders only: asking for open ones asks BingX nothing.
    let before = fake.server.request_count();
    let page = connection
        .order_history(&only(OrderStatus::Open), None)
        .unwrap();
    assert!(page.items.is_empty() && page.next_cursor.is_none());
    assert_eq!(fake.server.request_count(), before);
    let all = connection
        .order_history(&HistoryFilter::default(), None)
        .unwrap();
    assert_eq!(all.items.len(), 2);
}

#[test]
fn trades_are_listed_with_their_fees_and_who_made_the_market() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    fake.set_order(id.as_str(), "PARTIALLY_FILLED", "0.0004");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let by_order = connection
        .fills(
            &FillFilter {
                order: Some(id.clone()),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(by_order.items.len(), 2);
    assert!(by_order.items.iter().all(|fill| fill.order_id == id));
    let sizes: Vec<_> = by_order.items.iter().map(|fill| fill.size).collect();
    assert_eq!(sizes, [d("0.0006"), d("0.0004")]);
    let fill = &by_order.items[0];
    assert_eq!(fill.side, Side::Buy);
    assert_eq!(fill.liquidity, Some(Liquidity::Maker));
    assert_eq!(fill.price, d("90000.00"));
    // The fee is in BTC (the fake's choice): 0.000001 BTC at the trade's price, in USDT.
    assert_eq!(fill.fee, d("0.09"));
    let asked = fake
        .server
        .requests()
        .into_iter()
        .rfind(|r| r.path() == "/openApi/spot/v1/trade/myTrades")
        .unwrap();
    assert!(asked.query().contains("symbol=BTC-USDT") && asked.query().contains("orderId="));
    // With no market named, the markets the account uses are asked: the market of an order placed.
    let all = connection.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(all.items.len(), 2);
    assert_eq!(all.next_cursor, None);
    // An order BingX never listed has no trades, and nothing is asked.
    let before = fake.server.request_count();
    let none = connection
        .fills(
            &FillFilter {
                order: Some(OrderId::new("nonsense")),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert!(none.items.is_empty());
    assert_eq!(fake.server.request_count(), before);
}

#[test]
fn trades_of_markets_not_yet_seen_are_found_through_the_orders() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    fake.set_order(id.as_str(), "FILLED", "0.001");
    // A second connection has placed nothing: it learns the market from the order lists.
    let fresh = connect(&fake);
    let all = fresh.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(all.items.len(), 1);
}

#[test]
fn a_list_of_trades_without_its_list_is_an_error() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    fake.with_state(|s| s.omit_lists = vec!["/openApi/spot/v1/trade/myTrades".to_owned()]);
    let error = connection
        .fills(
            &FillFilter {
                order: Some(id),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
}
