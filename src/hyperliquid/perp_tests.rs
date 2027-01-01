//! Reading the perpetuals account, against the fake endpoints. Trading there: `perp_trading_tests`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::fake::{ACCOUNT, HyperliquidExchange, credentials};
use super::{HyperliquidPerp, HyperliquidPerpTestnet, PERP_ID, PERP_TESTNET_ID};
use rust_decimal::Decimal;

use crate::adapter::{Broker, Connection};
use crate::error::ErrorKind;
use crate::model::orders::FillFilter;
use crate::model::pending::{MemoryJournal, PendingJournal};
use crate::model::position::PositionSide;
use crate::model::reducer::Notice;
use crate::model::types::{
    AccountId, ClientOrderId, OrderDraft, OrderKind, OrderStatus, OrderType, ProductId, Side,
    TimeInForce,
};
use crate::runtime::{BrokerRuntime, LookedUp, NoticeSink, RuntimeConfig, Waker};
use crate::testing::ManualClock;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &HyperliquidExchange) -> Box<dyn Connection> {
    HyperliquidPerp
        .connect(&credentials(), &exchange.env())
        .expect("connect")
}

fn state(coin: &str, size: &str, value: &str, used: &str) -> Value {
    json!({
        "marginSummary": {"accountValue": value, "totalNtlPos": "0", "totalRawUsd": "0",
            "totalMarginUsed": used},
        "assetPositions": [{"type": "oneWay", "position": {
            "coin": coin, "szi": size, "leverage": {"type": "cross", "value": 5},
            "entryPx": "400", "positionValue": "800", "unrealizedPnl": "-1.5",
            "liquidationPx": null, "marginUsed": used, "maxLeverage": 20}}]
    })
}

fn order(coin: &str, oid: u64) -> Value {
    json!({"coin": coin, "side": "B", "limitPx": "1", "sz": "20", "origSz": "20", "oid": oid,
        "timestamp": 5, "orderType": "Take Profit Market", "isTrigger": true, "triggerPx": "3",
        "triggerCondition": "Price above 3", "tif": null})
}

#[test]
fn positions_of_every_exchange_are_shown_with_what_they_settle_in() {
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| {
        s.perp_states
            .insert(String::new(), state("BTC", "0.01", "1000", "160"));
        s.perp_states
            .insert("xyz".to_owned(), state("xyz:TSLA", "-2", "50.5", "40"));
        s.perp_states
            .insert("flx".to_owned(), state("flx:GOLD", "2", "70", "30"));
    });
    let connection = connect(&exchange);
    let positions = connection.positions().unwrap();
    let shown: Vec<_> = positions
        .iter()
        .map(|p| (p.product.as_str(), p.side, p.settle_asset.as_str()))
        .collect();
    assert_eq!(
        shown,
        [
            ("BTC", PositionSide::Long, "USDC"),
            ("flx:GOLD", PositionSide::Long, "USDH"),
            ("xyz:TSLA", PositionSide::Short, "USDC"),
        ]
    );
    // An account with a balance on each exchange: added up by asset.
    let margin = connection.margin().unwrap();
    let shown: Vec<_> = margin
        .iter()
        .map(|m| {
            (
                m.asset.as_str(),
                m.equity,
                m.used_margin,
                m.available_margin,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("USDC", Some(d("1050.5")), Some(d("200")), None),
            ("USDH", Some(d("70")), Some(d("30")), None),
        ]
    );
    assert!(connection.balances().unwrap().is_empty());
}

#[test]
fn available_margin_is_what_the_exchange_states_and_unknown_where_one_does_not() {
    let exchange = HyperliquidExchange::start();
    let with = |mut answer: Value, free: &str| {
        answer["withdrawable"] = json!(free);
        answer
    };
    exchange.rest.with_state(|s| {
        s.perp_states.insert(
            String::new(),
            with(state("BTC", "0.01", "1000", "160"), "700.5"),
        );
        s.perp_states.insert(
            "xyz".to_owned(),
            with(state("xyz:TSLA", "-1", "50.5", "40"), "10"),
        );
    });
    let free =
        |exchange: &HyperliquidExchange| connect(exchange).margin().unwrap()[0].available_margin;
    assert_eq!(free(&exchange), Some(d("710.5")));
    exchange.rest.with_state(|s| {
        s.perp_states
            .insert("xyz".to_owned(), state("xyz:TSLA", "-1", "50.5", "40"));
    });
    assert_eq!(free(&exchange), None);
}

#[test]
fn an_account_with_one_balance_has_its_margin_there() {
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| {
        s.mode = Some("unifiedAccount".to_owned());
        s.perp_states
            .insert(String::new(), state("BTC", "0.01", "3", "160"));
    });
    let connection = connect(&exchange);
    assert_eq!(connection.positions().unwrap().len(), 1);
    let margin = connection.margin().unwrap();
    // UBTC settles nothing, so it is no margin; the exchange's own figure means nothing here.
    assert_eq!(margin.len(), 1);
    assert_eq!(margin[0].asset, "USDC");
    assert_eq!(margin[0].wallet_balance, Some(d("10000")));
    assert_eq!(margin[0].equity, None);
}

#[test]
fn a_position_that_cannot_be_read_is_an_error() {
    let exchange = HyperliquidExchange::start();
    let mut odd = state("BTC", "0.01", "3", "1");
    odd["assetPositions"][0]["position"]["entryPx"] = json!(null);
    exchange
        .rest
        .with_state(|s| s.perp_states.insert(String::new(), odd));
    assert_eq!(
        connect(&exchange).positions().unwrap_err().kind,
        ErrorKind::Invalid
    );
}

/// Asking every exchange every few seconds would use up what an address may ask.
#[test]
fn an_exchange_where_the_account_holds_nothing_is_asked_once_a_minute() {
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| {
        s.perp_states
            .insert("xyz".to_owned(), state("xyz:TSLA", "1", "50", "40"));
        s.extra_orders
            .insert("xyz".to_owned(), vec![order("xyz:TSLA", 4)]);
    });
    let clock = Arc::new(ManualClock::new(0));
    let env = exchange.env().with_clock(clock.clone());
    let connection = HyperliquidPerp.connect(&credentials(), &env).unwrap();
    let read = |what: &str| {
        let before = exchange.rest.count(what);
        connection.positions().unwrap();
        assert_eq!(connection.open_orders().unwrap().len(), 1);
        exchange.rest.count(what) - before
    };
    assert_eq!(read("clearinghouseState"), 3);
    assert_eq!(read("clearinghouseState"), 1);
    assert_eq!(read("frontendOpenOrders"), 1);
    clock.advance(56_000);
    assert_eq!(read("clearinghouseState"), 3);
    clock.advance(56_000);
    assert_eq!(read("frontendOpenOrders"), 3);
}

#[test]
fn spot_orders_and_trades_are_left_to_the_spot_venue() {
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| {
        s.extra_orders
            .insert(String::new(), vec![order("BTC", 1), order("@107", 2)]);
        s.fills = vec![
            json!({"coin": "@107", "px": "2", "sz": "3", "side": "A", "time": 7, "oid": 1,
                "tid": 1, "fee": "0.5", "feeToken": "USDC"}),
            json!({"coin": "xyz:TSLA", "px": "2", "sz": "3", "side": "A", "time": 7, "oid": 1,
                "tid": 2, "fee": "0.5", "feeToken": "USDC"}),
        ];
    });
    let connection = connect(&exchange);
    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].order_type, OrderType::TakeProfitMarket);
    let fills = connection
        .fills(&FillFilter::default(), None)
        .unwrap()
        .items;
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].product, ProductId::new("xyz:TSLA"));
    assert_eq!(fills[0].fee, d("0.5"));
}

struct Quiet;

impl Waker for Quiet {
    fn wake(&self) {}
}

#[derive(Default)]
struct Notices(Mutex<Vec<Notice>>);

impl NoticeSink for Notices {
    fn notice(&self, notice: Notice) {
        self.0.lock().unwrap().push(notice);
    }
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Through the runtime: a message about a market of an exchange that was empty has it read again.
#[test]
fn the_runtime_shows_a_position_as_soon_as_the_stream_names_its_market() {
    let exchange = HyperliquidExchange::start();
    let config = RuntimeConfig::new(
        exchange.env(),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Notices::default()),
    );
    let mut config = config.fast();
    // The minute's own read must not be what finds it.
    config.safety_poll = Duration::from_secs(3600);
    let runtime = BrokerRuntime::start(&HyperliquidPerp, credentials(), config);
    wait_until("the account", || runtime.snapshot().is_live());
    assert_eq!(runtime.snapshot().broker, PERP_ID);
    assert!(runtime.snapshot().positions.is_empty());
    wait_until("the stream", || exchange.stream.requests().len() >= 2);

    exchange.rest.with_state(|s| {
        s.perp_states
            .insert("xyz".to_owned(), state("xyz:TSLA", "1", "50", "40"));
    });
    exchange.stream.push(
        "userFills",
        &json!({"user": ACCOUNT, "fills": [{"coin": "xyz:TSLA", "px": "400", "sz": "1",
            "side": "B", "time": 9, "oid": 3, "tid": 4, "fee": "0.1", "feeToken": "USDC"}]}),
    );
    wait_until("the position", || runtime.snapshot().positions.len() == 1);
    runtime.stop();
}

/// The answer to an order is lost and the exchange cannot find it by its id yet, but lists it among
/// the open orders: it is one order, and shown as one.
#[test]
fn an_unconfirmed_order_that_is_listed_is_shown_once() {
    let exchange = HyperliquidExchange::start_play();
    let journal = Arc::new(MemoryJournal::new());
    let config = RuntimeConfig::new(
        exchange.env(),
        Arc::clone(&journal) as Arc<dyn PendingJournal>,
        Arc::new(Quiet),
        Arc::new(Notices::default()),
    );
    let runtime = BrokerRuntime::start(&HyperliquidPerpTestnet, credentials(), config.fast());
    wait_until("the account", || runtime.snapshot().is_live());
    exchange.rest.with_state(|s| s.miss_client_lookup = true);
    exchange.command("lose answer");
    let draft = OrderDraft {
        product: ProductId::new("BTC"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.002".parse().unwrap(),
            price: "80000".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let answer = runtime.submit(draft, AccountId::new(ACCOUNT)).wait();
    assert_eq!(answer.unwrap_err().kind, ErrorKind::OutcomeUnknown);
    wait_until("the listing", || runtime.snapshot().orders.len() == 1);
    assert!(runtime.snapshot().pending.is_empty(), "one order, one row");
    let unresolved = || journal.unresolved(PERP_TESTNET_ID).unwrap().len();
    assert_eq!(unresolved(), 1, "its record stays until it is looked up");
    exchange.rest.with_state(|s| s.miss_client_lookup = false);
    wait_until("the lookup", || unresolved() == 0);
    assert_eq!(runtime.snapshot().orders.len(), 1);
    assert_eq!(exchange.rest.count("order"), 1);
    runtime.stop();
}

/// Whatever the broker said of an order before the connection was lost is worth nothing after: the
/// interface tells by this number, also when it drew nothing in between.
#[test]
fn each_return_of_the_connection_is_counted() {
    let exchange = HyperliquidExchange::start_play();
    let config = RuntimeConfig::new(
        exchange.env(),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Notices::default()),
    );
    let runtime = BrokerRuntime::start(&HyperliquidPerpTestnet, credentials(), config.fast());
    wait_until("the account", || runtime.snapshot().is_live());
    let first = runtime.snapshot().connected;
    assert!(first > 0);
    // Reading again while the connection holds is not a return.
    let read = runtime.snapshot().last_sync_ms;
    runtime.refresh();
    wait_until("another read", || runtime.snapshot().last_sync_ms != read);
    assert_eq!(runtime.snapshot().connected, first);

    exchange.command("drop");
    wait_until("the connection to be back", || {
        let now = runtime.snapshot();
        now.is_live() && now.connected > first
    });
    runtime.stop();
}

/// Two orders whose answers are lost: the one that is listed is shown as it is, the other stays
/// unconfirmed.
#[test]
fn of_two_unconfirmed_orders_only_the_listed_one_stops_being_one() {
    let exchange = HyperliquidExchange::start_play();
    let config = RuntimeConfig::new(
        exchange.env(),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Notices::default()),
    );
    let runtime = BrokerRuntime::start(&HyperliquidPerpTestnet, credentials(), config.fast());
    wait_until("the account", || runtime.snapshot().is_live());
    exchange.rest.with_state(|s| s.miss_client_lookup = true);
    for (lost, price) in [("lose answer", "80000"), ("lose request", "81000")] {
        exchange.command(lost);
        let draft = OrderDraft {
            product: ProductId::new("BTC"),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: "0.002".parse().unwrap(),
                price: price.parse().unwrap(),
                tif: TimeInForce::GoodTilCancelled,
                post_only: false,
            },
            approved: Default::default(),
            reduce_only: false,
        };
        let answer = runtime.submit(draft, AccountId::new(ACCOUNT)).wait();
        assert_eq!(answer.unwrap_err().kind, ErrorKind::OutcomeUnknown);
    }
    wait_until("the listing", || runtime.snapshot().orders.len() == 1);
    let shown = runtime.snapshot();
    assert_eq!(shown.orders[0].order.limit_price, Some(d("80000")));
    let unconfirmed: Vec<_> = shown
        .pending
        .iter()
        .map(|pending| pending.draft.working_price())
        .collect();
    assert_eq!(unconfirmed, [Some(d("81000"))]);
    runtime.stop();
}

/// A runtime whose order was lost on its way, and that order's id. Nothing looks it up but the user,
/// past the one time right after it was lost.
fn with_a_lost_order(
    exchange: &HyperliquidExchange,
    clock: &Arc<ManualClock>,
    notices: &Arc<Notices>,
    journal: &Arc<MemoryJournal>,
) -> (BrokerRuntime, ClientOrderId) {
    let config = RuntimeConfig::new(
        exchange.env_at(clock.clone()),
        Arc::clone(journal) as Arc<dyn PendingJournal>,
        Arc::new(Quiet),
        Arc::clone(notices) as Arc<dyn NoticeSink>,
    );
    let mut config = config.fast();
    config.reconcile_every = Duration::from_secs(3600);
    let runtime = BrokerRuntime::start(&HyperliquidPerpTestnet, credentials(), config);
    wait_until("the account", || runtime.snapshot().is_live());
    exchange.command("lose request");
    let draft = OrderDraft {
        product: ProductId::new("BTC"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: d("0.002"),
            price: d("80000"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let answer = runtime.submit(draft, AccountId::new(ACCOUNT)).wait();
    assert_eq!(answer.unwrap_err().kind, ErrorKind::OutcomeUnknown);
    let id = runtime.snapshot().pending[0].client_id.clone();
    (runtime, id)
}

/// Looking an unconfirmed order up sends nothing, neither while it could still arrive nor when that
/// is over and it is known not to be there.
#[test]
fn looking_a_lost_order_up_never_sends_it() {
    let exchange = HyperliquidExchange::start_play();
    let clock = Arc::new(ManualClock::default());
    let notices = Arc::new(Notices::default());
    let journal = Arc::new(MemoryJournal::new());
    let (runtime, id) = with_a_lost_order(&exchange, &clock, &notices, &journal);
    let sent = || exchange.rest.with_state(|s| s.actions.len());
    let before = sent();
    let look_up = || runtime.look_up(id.clone(), AccountId::new(ACCOUNT)).wait();
    assert_eq!(look_up().unwrap(), LookedUp::NotListedYet);
    assert_eq!(runtime.snapshot().pending.len(), 1);

    clock.advance(5 * 60_000);
    wait_until("the connection to be back", || runtime.snapshot().is_live());
    assert_eq!(look_up().unwrap(), LookedUp::NotPlaced);
    assert!(runtime.snapshot().pending.is_empty());
    assert!(journal.unresolved(PERP_TESTNET_ID).unwrap().is_empty());
    assert_eq!(notices.0.lock().unwrap().len(), 1, "it is said why");
    assert_eq!(look_up().unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(sent(), before, "nothing was sent again");
    assert!(exchange.rest.with_state(|s| s.orders.is_empty()));
    runtime.stop();
}

/// It arrived after all, and has filled by the time the user looks: that is what is told of it.
#[test]
fn a_lost_order_that_is_found_is_told_with_its_status() {
    // The runtime looks once itself, right after the loss. On a busy computer that can come so late
    // that it finds the order first, and nothing is left to look up: then once more.
    for _ in 0..5 {
        if let Some(found) = look_for_a_lost_order_that_filled() {
            assert_eq!(found, LookedUp::Found(OrderStatus::Filled));
            return;
        }
    }
    panic!("the runtime was always first");
}

/// `None` when the runtime found it before it was asked to.
fn look_for_a_lost_order_that_filled() -> Option<LookedUp> {
    let exchange = HyperliquidExchange::start_play();
    let clock = Arc::new(ManualClock::default());
    let notices = Arc::new(Notices::default());
    let journal = Arc::new(MemoryJournal::new());
    let (runtime, id) = with_a_lost_order(&exchange, &clock, &notices, &journal);
    std::thread::sleep(Duration::from_millis(500));
    let before = exchange.rest.with_state(|s| s.actions.len());
    exchange.rest.with_state(|s| {
        let index = s.add_foreign_order("BTC", true, d("0.002"), d("80000"));
        s.orders[index].cloid = super::mapping::wire_client_id(id.as_str());
        s.orders[index].filled = d("0.002");
        s.orders[index].status = "filled".to_owned();
    });
    let found = runtime.look_up(id, AccountId::new(ACCOUNT)).wait();
    assert!(runtime.snapshot().pending.is_empty());
    let sent = exchange.rest.with_state(|s| s.actions.len());
    assert_eq!(sent, before, "nothing was sent again");
    runtime.stop();
    match found {
        Err(error) if error.kind == ErrorKind::NotFound => None,
        found => Some(found.unwrap()),
    }
}
