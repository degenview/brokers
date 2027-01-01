use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use super::fake::{self, FakeForexCom};
use super::*;
use crate::error::ErrorKind;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::orders::{FillFilter, HistoryFilter};
use crate::model::pending::MemoryJournal;
use crate::model::position::PositionSide;
use crate::model::reducer::Notice;
use crate::model::types::{
    AccountKind, ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType,
    Side, TimeInForce,
};
use crate::runtime::{BrokerRuntime, BrokerSnapshot, NoticeSink, RuntimeConfig, Status, Waker};

struct Quiet;
impl Waker for Quiet {
    fn wake(&self) {}
}
impl NoticeSink for Quiet {
    fn notice(&self, _notice: Notice) {}
}

#[derive(Default)]
struct Events(Mutex<Vec<StreamEvent>>);
impl EventSink for Events {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

fn d(text: &str) -> crate::Decimal {
    text.parse().unwrap()
}

fn connect(fake: &FakeForexCom) -> Box<dyn Connection> {
    ForexCom
        .connect(&fake::credentials(), &fake.env())
        .expect("connect")
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A long with a stop and a limit, and an order that waits to open another.
fn holding() -> FakeForexCom {
    let fake = FakeForexCom::start();
    fake.with_account(|a| {
        let mut long = fake::position(11, "EUR/USD", "buy", 1000.0, 1.0855);
        long["StopOrder"] = json!({"OrderId": 12, "TriggerPrice": 1.07, "Quantity": 1000});
        long["LimitOrder"] = json!({"OrderId": 13, "TriggerPrice": 1.1});
        a.positions = vec![
            long,
            fake::position(14, "Germany 40", "sell", 2.0, 18_250.5),
        ];
        // The host lists the stop with the others too, and it must be shown once.
        a.orders = vec![
            fake::order(12, "EUR/USD", "sell", 1000.0, 1.07),
            fake::order(21, "GBP/USD", "buy", 500.0, 1.25),
        ];
    });
    fake
}

#[test]
fn a_chart_is_the_market_of_the_same_name() {
    let resolve = |source: &str, symbol: &str| {
        ForexCom.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    };
    for (symbol, id) in [
        ("EUR_USD", "EUR_USD"),
        ("eur/usd", "EUR_USD"),
        ("GERMANY_40", "GERMANY_40"),
    ] {
        assert_eq!(
            resolve("forexcom", symbol),
            ProductResolution::Market(ProductId::new(id))
        );
    }
    assert_eq!(resolve("forexcom", " / "), ProductResolution::Unrecognised);
    assert_eq!(
        resolve("oanda", "EUR_USD"),
        ProductResolution::OtherSource {
            expected: "forexcom"
        }
    );
}

#[test]
fn a_position_is_listed_in_the_venues_own_figures() {
    let fake = holding();
    let connection = connect(&fake);
    let account = &connection.session().accounts[0];
    assert_eq!(account.id.as_str(), fake::CLIENT_ACCOUNT.to_string());
    assert_eq!(account.kind, AccountKind::Derivatives);

    let positions = connection.positions().unwrap();
    assert_eq!(positions.len(), 2);
    let long = &positions[0];
    assert_eq!(long.product, ProductId::new("EUR_USD"));
    assert_eq!(long.side, PositionSide::Long);
    assert_eq!(long.id.as_deref(), Some("11"));
    assert_eq!((long.size, long.entry_price), (d("1000"), d("1.0855")));
    // Nothing CIAPI did not send is worked out.
    assert_eq!((long.mark_price, long.unrealized_pnl), (None, None));
    assert_eq!(long.settle_asset, "USD");
    assert_eq!(positions[1].product, ProductId::new("GERMANY_40"));
    assert_eq!(positions[1].side, PositionSide::Short);
    assert_eq!(positions[1].entry_price, d("18250.5"));

    let margin = connection.margin().unwrap();
    assert_eq!(margin[0].asset, "USD");
    assert_eq!(margin[0].wallet_balance, Some(d("10000.5")));
    assert_eq!(margin[0].equity, Some(d("10120.75")));
    assert_eq!(margin[0].available_margin, Some(d("9870.75")));
    assert_eq!(margin[0].used_margin, Some(d("250")));
    assert_eq!(margin[0].unrealized_pnl, Some(d("120.25")));
}

#[test]
fn a_numbered_duration_is_named_by_the_lookup_which_is_asked_once() {
    let fake = holding();
    fake.with_account(|a| {
        a.orders[1]["Applicability"] = json!(3);
        a.orders[1]["ExpiryDateTimeUTC"] = json!("/Date(1700000600000)/");
    });
    let connection = connect(&fake);
    for _ in 0..2 {
        let orders = connection.open_orders().unwrap();
        let by_id = |id: &str| orders.iter().find(|o| o.id == OrderId::new(id)).unwrap();
        assert_eq!(by_id("12").tif, Some(TimeInForce::GoodTilCancelled));
        assert_eq!(
            by_id("21").tif,
            Some(TimeInForce::GoodTilDate(1_700_000_600_000))
        );
    }
    assert_eq!(fake.requests_to(api::LOOKUP), 1);
}

#[test]
fn orders_are_listed_when_the_duration_lookup_is_refused() {
    let fake = holding();
    fake.with_account(|a| a.no_lookup = true);
    let orders = connect(&fake).open_orders().unwrap();
    assert_eq!(orders.len(), 3);
    assert!(orders.iter().all(|o| o.tif.is_none()));
}

#[test]
fn a_closed_trade_is_a_fill_of_the_size_that_traded() {
    let fake = FakeForexCom::start();
    fake.with_account(|a| {
        let mut closed = fake::trade(41, "EUR/USD", "buy", 1.08, 1_700_000_000_000);
        closed["Quantity"] = json!(0);
        let mut partly = fake::trade(42, "EUR/USD", "sell", 1.09, 1_700_000_001_000);
        partly["Quantity"] = json!(400);
        partly["OpeningOrderIds"] = json!([41]);
        a.trades = vec![closed, partly];
    });
    let page = connect(&fake).fills(&FillFilter::default(), None).unwrap();
    let sizes: Vec<_> = page.items.iter().map(|f| f.size).collect();
    assert_eq!(sizes, [d("1000"), d("1000")]);
}

#[test]
fn a_position_that_cannot_be_read_is_not_left_out() {
    let fake = FakeForexCom::start();
    let connection = connect(&fake);
    fake.with_account(|a| {
        let mut row = fake::position(11, "EUR/USD", "buy", 1000.0, 1.0855);
        row["Direction"] = json!("sideways");
        a.positions = vec![row];
    });
    assert_eq!(connection.positions().unwrap_err().kind, ErrorKind::Invalid);
}

#[test]
fn working_orders_say_what_they_are_only_where_it_is_known() {
    let fake = holding();
    let orders = connect(&fake).open_orders().unwrap();
    let by_id = |id: &str| orders.iter().find(|o| o.id == OrderId::new(id)).unwrap();
    assert_eq!(orders.len(), 3);
    let stop = by_id("12");
    assert_eq!(stop.order_type, OrderType::StopMarket);
    assert_eq!((stop.side, stop.stop_price), (Side::Sell, Some(d("1.07"))));
    let limit = by_id("13");
    assert_eq!(limit.order_type, OrderType::Limit);
    assert_eq!(
        (limit.limit_price, limit.stop_price),
        (Some(d("1.1")), None)
    );
    assert_eq!(limit.size, Some(OrderSize::Base(d("1000"))));
    // The list's type numbers are not documented.
    let entry = by_id("21");
    assert_eq!(entry.order_type, OrderType::Other);
    assert_eq!(entry.stop_price, Some(d("1.25")));
    assert_eq!(entry.status, OrderStatus::Open);
    assert_eq!(entry.created_ms, Some(1_700_000_000_000));
}

#[test]
fn past_orders_and_trades_are_read_and_paged() {
    let fake = FakeForexCom::start();
    fake.with_account(|a| {
        a.order_history = [(31, 3), (32, 4)]
            .into_iter()
            .map(|(id, status)| {
                json!({
                    "OrderId": id, "MarketName": "EUR/USD", "Direction": "buy",
                    "OriginalQuantity": 1000, "Price": 1.09, "TriggerPrice": 1.089,
                    "StatusId": status, "CreatedDateTimeUtc": 1_700_000_000 + id,
                })
            })
            .collect();
        a.trades = (1..=3)
            .map(|n| fake::trade(40 + n, "EUR/USD", "buy", 1.08, 1_700_000_000_000 + n))
            .collect();
    });
    let connection = connect(&fake);

    let history = connection
        .order_history(&HistoryFilter::default(), None)
        .unwrap();
    assert_eq!(history.items[0].status, OrderStatus::Cancelled);
    assert_eq!(history.items[1].status, OrderStatus::Filled);
    assert_eq!(history.items[1].average_price, Some(d("1.09")));
    assert_eq!(
        connection.order(&OrderId::new("31")).unwrap().status,
        OrderStatus::Filled
    );
    assert_eq!(
        connection.order(&OrderId::new("99")).unwrap_err().kind,
        ErrorKind::NotFound
    );

    let filter = FillFilter {
        limit: 2,
        ..FillFilter::default()
    };
    let first = connection.fills(&filter, None).unwrap();
    let ids = |page: &crate::model::orders::Page<crate::model::types::LiveFill>| {
        page.items.iter().map(|f| f.id.clone()).collect::<Vec<_>>()
    };
    assert_eq!(ids(&first), ["43", "42"]);
    let second = connection
        .fills(&filter, first.next_cursor.as_deref())
        .unwrap();
    assert_eq!(ids(&second), ["41"]);
    assert_eq!(second.next_cursor, None);
}

#[test]
fn a_session_that_ran_out_is_opened_again_once() {
    let fake = holding();
    let connection = connect(&fake);
    fake.with_account(|a| a.expired = true);
    assert_eq!(connection.positions().unwrap().len(), 2);
    assert_eq!(fake.requests_to(api::SESSION), 2);
}

#[test]
fn connections_that_share_a_session_do_not_put_each_other_out() {
    let fake = holding();
    // The fake takes the latest session only, as a host that ends the older one does.
    let env = fake
        .env()
        .with_sessions(Arc::new(api::OwnSession::default()));
    let connect = || {
        ForexCom
            .connect(&fake::credentials(), &env)
            .expect("connect")
    };
    let (one, other) = (connect(), connect());
    one.positions().unwrap();
    other.positions().unwrap();
    one.positions().unwrap();
    assert_eq!(fake.requests_to(api::SESSION), 1);
    // The host forgets it: it is opened once more, for both.
    fake.with_account(|a| a.expired = true);
    one.positions().unwrap();
    other.positions().unwrap();
    assert_eq!(fake.requests_to(api::SESSION), 2);
}

#[test]
fn a_refused_password_is_sent_once() {
    let fake = FakeForexCom::start();
    let wrong = fake::credentials().with(descriptor::PASSWORD, "not-the-password");
    let error = ForexCom.connect(&wrong, &fake.env()).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert_eq!(
        error.user_text,
        "FOREX.com refused the username, password or AppKey."
    );
    assert_eq!(fake.requests_to(api::SESSION), 1);
}

#[test]
fn throttling_is_told_apart_from_a_refusal() {
    let fake = FakeForexCom::start();
    let connection = connect(&fake);
    fake.with_account(|a| a.throttled = true);
    assert!(matches!(
        connection.positions().unwrap_err().kind,
        ErrorKind::RateLimited { .. }
    ));
}

#[test]
fn no_credential_or_session_reaches_an_error() {
    let fake = FakeForexCom::start();
    let connection = connect(&fake);
    fake.with_account(|a| a.throttled = true);
    let mut errors = vec![connection.positions().unwrap_err()];
    // A host that echoes what it was sent, in a failed answer and in a successful one.
    for status in [400, 200] {
        let echo = crate::testing::mock::MockServer::start(move |request| {
            crate::testing::mock::Reply::json(
                status,
                json!({"ErrorMessage": request.body, "ErrorCode": 4000}).to_string(),
            )
        });
        let env = fake.env().with_loopback_base_url(echo.url.clone());
        errors.push(ForexCom.connect(&fake::credentials(), &env).err().unwrap());
    }
    for error in errors {
        let shown = format!("{error:?} {error}");
        for secret in [fake::USER, fake::SECRET, fake::KEY, "session-token"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}

#[test]
fn nothing_is_ever_sent_to_trade() {
    let fake = holding();
    let connection = connect(&fake);
    let draft = OrderDraft {
        product: ProductId::new("EUR_USD"),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Base(d("1000")),
        },
    };
    assert_eq!(
        connection
            .place(&draft, &ClientOrderId::new("c1"))
            .unwrap_err()
            .kind,
        ErrorKind::Unsupported
    );
    assert!(connection.cancel(&[OrderId::new("12")]).is_err());
    let only_reads = fake.with_account(|a| {
        a.requests_seen
            .iter()
            .all(|r| r.starts_with("GET ") || r == "POST /v2/session")
    });
    assert!(only_reads);
}

#[test]
fn the_poll_says_to_read_again_only_when_something_changed() {
    let fake = holding();
    let connection = connect(&fake);
    let events = Arc::new(Events::default());
    let _stream = connection
        .open_stream(Arc::clone(&events) as Arc<dyn EventSink>)
        .unwrap();
    wait_for("the first look", || !events.0.lock().unwrap().is_empty());
    wait_for("two more looks", || fake.requests_to(api::ORDERS) >= 3);
    assert_eq!(*events.0.lock().unwrap(), [StreamEvent::Connected]);
    fake.with_account(|a| a.orders.clear());
    wait_for("the change", || events.0.lock().unwrap().len() > 1);
    assert_eq!(events.0.lock().unwrap()[1], StreamEvent::Gap);
}

#[test]
fn the_runtime_reads_the_account_and_refuses_orders() {
    let fake = holding();
    // A history with nothing in it must not hold the account back.
    fake.with_account(|a| a.no_trades = true);
    let config = RuntimeConfig::new(
        fake.env(),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(&ForexCom, fake::credentials(), config);
    wait_for("the account", || {
        let snapshot = runtime.snapshot();
        snapshot.status == Status::Live && snapshot.positions.len() == 2
    });
    let snapshot: Arc<BrokerSnapshot> = runtime.snapshot();
    assert_eq!(snapshot.margin.len(), 1);
}
