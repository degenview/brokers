use std::sync::Arc;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde_json::json;

use super::fake::{self, FakePerp};
use super::*;
use crate::adapter::MarketRef;
use crate::error::ErrorKind;
use crate::model::orders::{FillFilter, HistoryFilter};
use crate::model::pending::MemoryJournal;
use crate::model::position::{MarginMode, PositionSide};
use crate::model::reducer::Notice;
use crate::model::types::{
    AccountKind, ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType,
    Side,
};
use crate::runtime::{BrokerRuntime, BrokerSnapshot, NoticeSink, RuntimeConfig, Status, Waker};

struct Quiet;
impl Waker for Quiet {
    fn wake(&self) {}
}
impl NoticeSink for Quiet {
    fn notice(&self, _notice: Notice) {}
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(fake: &FakePerp) -> Box<dyn Connection> {
    BingxPerp
        .connect(&fake::credentials(), &fake.env())
        .expect("connect")
}

fn now() -> i64 {
    crate::adapter::Clock::now_ms(&crate::adapter::SystemClock)
}

fn draft() -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTC-USDT"),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Base(d("0.01")),
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

#[test]
fn a_perpetual_chart_is_the_contract_and_a_spot_chart_is_not() {
    for broker in [&BingxPerp as &dyn Broker, &BingxPerpDemo] {
        let resolve = |source: &str, symbol: &str| {
            broker.resolve_market(&MarketRef {
                source: source.to_owned(),
                symbol: symbol.to_owned(),
            })
        };
        assert_eq!(
            resolve("bingx", "BTCUSDT.P"),
            ProductResolution::Market(ProductId::new("BTC-USDT"))
        );
        assert_eq!(resolve("bingx", "BTCUSDT"), ProductResolution::Unrecognised);
        assert_eq!(
            resolve("bybit", "BTCUSDT.P"),
            ProductResolution::OtherSource { expected: "bingx" }
        );
    }
}

#[test]
fn the_demo_venue_can_only_reach_the_demo_hosts() {
    for url in [DEMO.base_url, DEMO.ws_url] {
        assert!(url.contains("vst"), "{url}");
    }
    for url in [REAL.base_url, REAL.ws_url] {
        assert!(!url.contains("vst"), "{url}");
    }
    assert_eq!(DEMO.descriptor.id, DEMO_ID);
    assert!(!DEMO.descriptor.real_money);
    assert!(REAL.descriptor.real_money);
    for descriptor in [REAL.descriptor, DEMO.descriptor] {
        assert!(
            descriptor.read_only && descriptor.positions,
            "{}",
            descriptor.id
        );
    }
}

#[test]
fn a_connection_is_a_derivatives_account_and_says_what_the_key_may_do() {
    let fake = FakePerp::start();
    let session = connect(&fake).session().clone();
    assert_eq!(session.accounts[0].kind, AccountKind::Derivatives);
    assert_eq!(session.accounts[0].id.as_str(), crate::bingx::fake::UID);
    assert!(!session.permissions.can_trade && !session.permissions.can_transfer);

    fake.with_account(|a| a.permissions = vec![2, 3, 5]);
    let permissions = connect(&fake).session().permissions;
    assert!(permissions.can_trade && permissions.can_transfer);
}

#[test]
fn positions_are_read_with_side_mark_and_only_what_the_venue_said() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        a.positions = vec![
            fake::position("BTC-USDT", "LONG", "0.01", 72_123.45),
            // One-way mode: the sign says the side. No liquidation price.
            fake::position("ETH-USDT", "BOTH", "-2", 0.0),
            fake::position("SOL-USDT", "LONG", "0", 1.0),
        ];
    });
    let positions = connect(&fake).positions().unwrap();
    assert_eq!(
        positions.len(),
        2,
        "a row that holds nothing is no position"
    );

    let long = &positions[0];
    assert_eq!(long.side, PositionSide::Long);
    assert_eq!(long.size, d("0.01"));
    assert_eq!(long.entry_price, d("90000.0"));
    assert_eq!(long.mark_price, Some(d("89875.0")));
    assert_eq!(long.liquidation_price, Some(d("72123.45")));
    assert_eq!(long.leverage, Some(d("5")));
    assert_eq!(long.margin_mode, Some(MarginMode::Isolated));
    assert_eq!(long.settle_asset, "USDT");

    let short = &positions[1];
    assert_eq!((short.side, short.size), (PositionSide::Short, d("2")));
    assert_eq!(short.liquidation_price, None);
    assert_eq!(short.mark_price, None);
}

#[test]
fn a_position_that_cannot_be_read_is_an_error_not_a_closed_position() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        let mut row = fake::position("BTC-USDT", "LONG", "0.01", 1.0);
        row["avgPrice"] = json!("");
        a.positions = vec![row];
    });
    assert_eq!(
        connect(&fake).positions().unwrap_err().kind,
        ErrorKind::Invalid
    );
}

#[test]
fn margin_is_the_venues_own_figures() {
    let fake = FakePerp::start();
    let margin = connect(&fake).margin().unwrap();
    assert_eq!(margin.len(), 1, "an asset never held is not listed");
    assert_eq!(margin[0].asset, "USDT");
    assert_eq!(margin[0].equity, Some(d("999.25")));
    assert_eq!(margin[0].available_margin, Some(d("819.25")));
}

#[test]
fn stop_and_take_profit_orders_say_what_they_are() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        a.orders = vec![
            fake::order(1, "STOP_MARKET", "NEW", "80000", now()),
            fake::order(2, "TAKE_PROFIT_MARKET", "NEW", "99000", now()),
            fake::order(3, "LIMIT", "PARTIALLYFILLED", "0", now()),
        ];
    });
    let connection = connect(&fake);
    let orders = connection.open_orders().unwrap();
    assert_eq!(orders[0].order_type, OrderType::StopMarket);
    assert_eq!(orders[0].marker_price(), Some(d("80000")));
    assert_eq!(orders[0].limit_price, None);
    assert_eq!(orders[1].order_type, OrderType::TakeProfitMarket);
    assert_eq!(orders[1].marker_price(), Some(d("99000")));
    assert_eq!(orders[2].status, OrderStatus::Open);
    assert_eq!(orders[2].marker_price(), Some(d("95000.0")));
    assert_eq!(connection.order(&orders[0].id).unwrap(), orders[0]);
    assert_eq!(
        connection
            .order(&OrderId::new("BTC-USDT:99"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn finished_orders_are_listed_a_week_at_a_time() {
    let fake = FakePerp::start();
    let week = 7 * 24 * 60 * 60 * 1000;
    fake.with_account(|a| {
        a.orders = vec![
            fake::order(1, "LIMIT", "CANCELLED", "0", now() - 3 * week),
            fake::order(2, "MARKET", "FILLED", "0", now() - 1000),
        ];
    });
    let connection = connect(&fake);
    let first = connection
        .order_history(&HistoryFilter::default(), None)
        .unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].status, OrderStatus::Filled);
    let second = connection
        .order_history(&HistoryFilter::default(), first.next_cursor.as_deref())
        .unwrap();
    assert_eq!(second.items[0].status, OrderStatus::Cancelled);
}

#[test]
fn fills_are_newest_first_and_page_backwards() {
    let fake = FakePerp::start();
    let base = now() - 10_000;
    fake.with_account(|a| {
        a.fills = (1..=3)
            .map(|n| {
                json!({"symbol": "BTC-USDT", "tradeId": n, "orderId": 7, "side": "BUY",
                    "price": "90000", "qty": "0.01", "commission": "-0.45", "role": "taker",
                    "filledTime": base + 1000 * n})
            })
            .collect();
    });
    let connection = connect(&fake);
    let filter = FillFilter {
        limit: 2,
        ..FillFilter::default()
    };
    let first = connection.fills(&filter, None).unwrap();
    assert_eq!(
        first.items.iter().map(|f| f.time_ms).collect::<Vec<_>>(),
        [base + 3000, base + 2000]
    );
    assert_eq!(first.items[0].fee, d("0.45"));
    let second = connection
        .fills(&filter, first.next_cursor.as_deref())
        .unwrap();
    assert_eq!(second.items[0].time_ms, base + 1000);
    assert_eq!(second.next_cursor, None);
}

#[test]
fn nothing_that_changes_the_account_is_ever_sent() {
    let fake = FakePerp::start();
    fake.with_account(|a| a.permissions = vec![2, 3]);
    let connection = connect(&fake);
    let spec = connection.product(&ProductId::new("BTC-USDT")).unwrap();
    assert!(!connection.capabilities(&spec).is_tradable());
    assert!(connection.preview(&draft()).is_err());
    assert!(
        connection
            .place(&draft(), &ClientOrderId::new("x"))
            .is_err()
    );
    assert!(connection.cancel(&[OrderId::new("BTC-USDT:1")]).is_err());
    fake.with_account(|a| {
        assert!(a.requests_seen.iter().all(|r| r.starts_with("GET ")));
    });
}

#[test]
fn an_error_never_repeats_the_key_or_the_signature() {
    let fake = FakePerp::start();
    let connection = connect(&fake);
    fake.with_account(|a| a.refuse_positions = true);
    let text = format!("{:?}", connection.positions().unwrap_err());
    for secret in [fake::SECRET, crate::bingx::fake::API_KEY, "signature="] {
        assert!(!text.contains(secret), "{text}");
    }
}

fn start(fake: &FakePerp) -> BrokerRuntime {
    let config = RuntimeConfig::new(
        fake.env(),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    BrokerRuntime::start(&BingxPerp, fake::credentials(), config)
}

fn wait(
    runtime: &BrokerRuntime,
    what: &str,
    until: impl Fn(&BrokerSnapshot) -> bool,
) -> Arc<BrokerSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = runtime.snapshot();
        if until(&snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "{what}: {:?}", snapshot.status);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_runtime_holds_positions_and_reads_them_again_when_the_venue_says_so() {
    let fake = FakePerp::start();
    let runtime = start(&fake);
    let live = wait(&runtime, "live", |s| s.status == Status::Live);
    assert!(live.positions.is_empty() && live.positions_ms.is_some());
    assert_eq!(live.margin[0].asset, "USDT");

    fake.with_account(|a| {
        a.positions = vec![fake::position("BTC-USDT", "LONG", "0.01", 72_000.0)];
    });
    fake.announce();
    let held = wait(&runtime, "position", |s| s.positions.len() == 1);

    // A read that fails keeps the last answer.
    fake.with_account(|a| a.refuse_positions = true);
    runtime.want_positions();
    let failed = wait(&runtime, "error", |s| s.last_error.is_some());
    assert_eq!(failed.positions, held.positions);
}

/// A venue that says to wait is left alone, whatever asks for the positions meanwhile: the news of a
/// trade, the screen, or a full read of the account.
#[test]
fn positions_are_not_asked_for_while_the_venue_says_to_wait() {
    let fake = FakePerp::start();
    let clock = Arc::new(crate::testing::ManualClock::new(0));
    let config = RuntimeConfig::new(
        fake.env().with_clock(clock.clone()),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    );
    let runtime = BrokerRuntime::start(&BingxPerp, fake::credentials(), config.fast());
    wait(&runtime, "live", |s| s.status == Status::Live);
    fake.with_account(|a| a.block_positions = true);
    let asked = || fake.requests_to("/user/positions");
    let before = asked();
    fake.announce();
    wait(&runtime, "the refusal", |s| s.last_error.is_some());
    for _ in 0..12 {
        fake.announce();
        runtime.want_positions();
        runtime.refresh();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(asked(), before + 1, "asked again during the block");

    // Once it is over they are read, and what happened meanwhile is seen.
    fake.with_account(|a| {
        a.block_positions = false;
        a.positions = vec![fake::position("BTC-USDT", "LONG", "0.01", 72_000.0)];
    });
    clock.advance(60 * 60 * 1000);
    wait(&runtime, "position", |s| s.positions.len() == 1);
}

/// What a listed order says of the position it is for. `reduceOnly` is in BingX's examples of an order
/// and not in its list of an order's fields: one-way, without it, nothing is known.
#[test]
fn an_order_names_the_position_it_is_for() {
    use crate::model::position::Closes;
    use crate::model::types::ActsOn;
    let order = |side: &str, leg: &str, reduce_only: Option<bool>| {
        let mut row = fake::order(1, "STOP_MARKET", "NEW", "80000", 1);
        row["side"] = json!(side);
        row["positionSide"] = json!(leg);
        if let Some(reduce_only) = reduce_only {
            row["reduceOnly"] = json!(reduce_only);
        }
        let row = serde_json::from_value(row).expect("an order");
        super::mapping::order_from(&row).expect("an order")
    };
    let fake = FakePerp::start();
    fake.with_account(|a| {
        a.positions = vec![fake::position("BTC-USDT", "LONG", "0.01", 72_000.0)];
    });
    let long = connect(&fake).positions().expect("positions").remove(0);
    for (side, leg, reduce_only, acts_on, closes) in [
        (
            "SELL",
            "LONG",
            Some(false),
            ActsOn::Leg(PositionSide::Long),
            Closes::Yes,
        ),
        // Opens a short beside the long, and protects nothing.
        (
            "SELL",
            "SHORT",
            Some(false),
            ActsOn::Leg(PositionSide::Short),
            Closes::No,
        ),
        (
            "SELL",
            "BOTH",
            Some(true),
            ActsOn::Market { reduce_only: true },
            Closes::Yes,
        ),
        (
            "SELL",
            "BOTH",
            Some(false),
            ActsOn::Market { reduce_only: false },
            Closes::No,
        ),
        ("SELL", "BOTH", None, ActsOn::NotStated, Closes::NotKnown),
        ("SELL", "", Some(true), ActsOn::NotStated, Closes::NotKnown),
        ("BUY", "BOTH", None, ActsOn::NotStated, Closes::No),
    ] {
        let order = order(side, leg, reduce_only);
        assert_eq!(order.acts_on, acts_on, "{side} {leg} {reduce_only:?}");
        assert_eq!(order.closes(&long), closes, "{side} {leg} {reduce_only:?}");
    }
}

#[test]
fn positions_on_screen_are_read_again_without_the_stream() {
    let fake = FakePerp::start();
    let runtime = start(&fake);
    wait(&runtime, "live", |s| s.status == Status::Live);
    let before = fake.requests_to("/user/positions");
    let deadline = Instant::now() + Duration::from_secs(5);
    while fake.requests_to("/user/positions") < before + 3 {
        runtime.want_positions();
        assert!(Instant::now() < deadline, "not read again");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_runtime_refuses_every_write_at_a_venue_that_only_reads() {
    let fake = FakePerp::start();
    let runtime = start(&fake);
    let live = wait(&runtime, "live", |s| s.status == Status::Live);
    let account = live.account.as_ref().unwrap().id.clone();
    let refused = |kind: ErrorKind| assert_eq!(kind, ErrorKind::Unsupported);
    refused(
        runtime
            .submit(draft(), account.clone())
            .wait()
            .unwrap_err()
            .kind,
    );
    refused(runtime.preview(draft(), account).wait().unwrap_err().kind);
    refused(
        runtime
            .cancel(vec![OrderId::new("BTC-USDT:1")])
            .wait()
            .unwrap_err()
            .kind,
    );
}

#[test]
fn a_stream_key_the_server_does_not_know_never_reads_as_connected() {
    let fake = FakePerp::start();
    fake.stream.reject_keys(true);
    let runtime = start(&fake);
    wait(&runtime, "reconnecting", |s| {
        matches!(s.status, Status::Reconnecting { .. })
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_ne!(runtime.snapshot().status, Status::Live);
    fake.stream.reject_keys(false);
    wait(&runtime, "live", |s| s.status == Status::Live);
}

#[test]
fn a_position_that_cannot_be_read_does_not_hold_back_the_rest_of_the_account() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        let mut row = fake::position("BTC-USDT", "LONG", "0.01", 1.0);
        row["avgPrice"] = json!("");
        a.positions = vec![row];
        a.orders = vec![fake::order(1, "STOP_MARKET", "NEW", "80000", now())];
    });
    let runtime = start(&fake);
    let live = wait(&runtime, "live", |s| {
        s.status == Status::Live && s.last_error.is_some()
    });
    assert_eq!(live.orders.len(), 1);
    assert_eq!(live.positions_ms, None, "not read, so not shown as none");
}

#[test]
fn fills_of_one_millisecond_are_not_lost_between_pages() {
    let fake = FakePerp::start();
    let time = now() - 1000;
    fake.with_account(|a| {
        a.fills = (1..=3)
            .map(|n| {
                json!({"symbol": "BTC-USDT", "tradeId": n, "orderId": 7, "side": "BUY",
                    "price": "90000", "qty": "0.01", "filledTime": time})
            })
            .collect();
    });
    let connection = connect(&fake);
    let filter = FillFilter {
        limit: 2,
        ..FillFilter::default()
    };
    let first = connection.fills(&filter, None).unwrap();
    let second = connection
        .fills(&filter, first.next_cursor.as_deref())
        .unwrap();
    assert_eq!((first.items.len(), second.items.len()), (2, 1));
    assert!(!first.items.contains(&second.items[0]));
}

fn fill(n: i64, symbol: &str, currency: &str, time_ms: i64) -> serde_json::Value {
    json!({"symbol": symbol, "tradeId": n, "orderId": n, "side": "BUY", "price": "90000",
        "qty": "0.01", "commissionAsset": currency, "filledTime": time_ms})
}

/// Every page of a list.
fn all_fills(connection: &dyn Connection, filter: &FillFilter) -> Vec<i64> {
    let mut times = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..50 {
        let page = connection.fills(filter, cursor.as_deref()).unwrap();
        times.extend(page.items.iter().map(|f| f.time_ms));
        cursor = page.next_cursor;
        if cursor.is_none() {
            return times;
        }
    }
    panic!("the list never ends");
}

#[test]
fn more_fills_than_one_answer_holds_are_all_listed_newest_first() {
    let fake = FakePerp::start();
    let base = now() - 6 * 24 * 60 * 60 * 1000;
    // Uneven, with a crowd at the new end.
    let times: Vec<i64> = (0..1200)
        .map(|n| base + n * 60_000)
        .chain((0..1500).map(|n| now() - 100_000 + n * 50))
        .collect();
    fake.with_account(|a| {
        a.fills = times
            .iter()
            .enumerate()
            .map(|(n, time)| fill(n as i64, "BTC-USDT", "USDT", *time))
            .collect();
    });
    let filter = FillFilter {
        limit: 1000,
        ..FillFilter::default()
    };
    let listed = all_fills(connect(&fake).as_ref(), &filter);
    let mut expected = times.clone();
    expected.sort_by_key(|t| std::cmp::Reverse(*t));
    assert_eq!(listed, expected);
}

#[test]
fn fills_of_every_settlement_asset_are_listed() {
    let fake = FakePerp::start();
    let time = now() - 1000;
    fake.with_account(|a| {
        a.fills = vec![
            fill(1, "BTC-USDT", "USDT", time),
            fill(2, "ETH-USDC", "USDC", time - 1000),
        ];
    });
    let connection = connect(&fake);
    let filter = FillFilter::default();
    assert_eq!(all_fills(connection.as_ref(), &filter), [time, time - 1000]);
    let usdc = FillFilter {
        product: Some(ProductId::new("ETH-USDC")),
        ..FillFilter::default()
    };
    assert_eq!(all_fills(connection.as_ref(), &usdc), [time - 1000]);
}

#[test]
fn demo_fills_are_asked_for_without_naming_the_demo_money() {
    let fake = FakePerp::start();
    let time = now() - 1000;
    fake.with_account(|a| a.fills = vec![fill(1, "BTC-USDT", "VST", time)]);
    let demo = BingxPerpDemo
        .connect(&fake::credentials(), &fake.env())
        .expect("connect");
    assert_eq!(all_fills(demo.as_ref(), &FillFilter::default()), [time]);
}

#[test]
fn more_finished_orders_than_one_answer_holds_are_all_listed() {
    let fake = FakePerp::start();
    let base = now() - 60 * 60 * 1000;
    fake.with_account(|a| {
        a.orders = (0..2500)
            .map(|n| fake::order(n, "LIMIT", "FILLED", "0", base + n * 1000))
            .collect();
    });
    let connection = connect(&fake);
    let mut seen = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = connection
            .order_history(&HistoryFilter::default(), cursor.as_deref())
            .unwrap();
        for order in page.items {
            assert!(seen.insert(order.id), "listed twice");
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 2500);
}

#[test]
fn a_pending_order_rests_and_a_trigger_order_keeps_its_prices() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        a.orders = vec![
            fake::order(1, "LIMIT", "PENDING", "", now()),
            fake::order(2, "TRIGGER_LIMIT", "NEW", "80000", now()),
            fake::order(3, "TRIGGER_MARKET", "NEW", "80000", now()),
        ];
    });
    let orders = connect(&fake).open_orders().unwrap();
    assert_eq!(orders[0].status, OrderStatus::Open);
    assert_eq!(orders[1].order_type, OrderType::StopLimit);
    assert_eq!(orders[1].limit_price, Some(d("95000.0")));
    assert_eq!(orders[2].order_type, OrderType::StopMarket);
    assert_eq!(orders[2].stop_price, Some(d("80000")));
}

#[test]
fn a_quote_is_read_as_the_public_service_writes_it() {
    let fake = FakePerp::start();
    let quote = connect(&fake).quote(&ProductId::new("BTC-USDT")).unwrap();
    assert_eq!(
        (quote.bid, quote.ask),
        (Some(d("89999.5")), Some(d("90000.5")))
    );
}

#[test]
fn a_filled_value_comes_from_the_average_price_not_the_rounded_cum_quote() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        let mut row = fake::order(1, "MARKET", "FILLED", "", now());
        row["executedQty"] = json!("0.0001");
        row["avgPrice"] = json!("81740.0");
        // As BingX writes it: whole units.
        row["cumQuote"] = json!("8");
        a.orders = vec![row];
    });
    let history = connect(&fake)
        .order_history(&HistoryFilter::default(), None)
        .unwrap();
    assert_eq!(history.items[0].filled_value, d("8.174"));
}

#[test]
fn a_demo_position_that_names_no_money_settles_in_the_demos_own() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        let mut row = fake::position("BTC-USDT", "LONG", "0.01", 1.0);
        row.as_object_mut().unwrap().remove("currency");
        a.positions = vec![row];
    });
    let positions = BingxPerpDemo
        .connect(&fake::credentials(), &fake.env())
        .expect("connect")
        .positions()
        .unwrap();
    assert_eq!(positions[0].settle_asset, "VST");
}

#[test]
fn a_stream_key_that_cannot_be_asked_for_is_not_worded_as_an_order() {
    // Nothing listens here: the request cannot complete.
    let api = crate::bingx::connection::open_api(
        &fake::credentials(),
        &Env::default(),
        "http://127.0.0.1:9",
        Duration::from_millis(1),
    );
    let error = api.create_listen_key().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transient);
    assert!(!error.to_string().contains("order"), "{error}");
}

#[test]
fn fills_that_cannot_be_read_are_said_and_do_not_hide_the_positions() {
    let fake = FakePerp::start();
    fake.with_account(|a| {
        a.positions = vec![fake::position("BTC-USDT", "LONG", "0.01", 72_000.0)];
        // A row of some other shape: no side, no quantity.
        a.fills = vec![json!({"symbol": "BTC-USDT", "orderId": 1, "price": "1",
            "filledTime": now() - 1_000})];
    });
    let error = connect(&fake)
        .fills(&FillFilter::default(), None)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let runtime = start(&fake);
    let live = wait(&runtime, "live", |s| s.status == Status::Live);
    assert_eq!(live.positions.len(), 1);
    assert!(live.fills.is_empty() && live.last_error.is_some());
}

#[test]
fn a_positions_error_is_gone_once_they_read_again() {
    let fake = FakePerp::start();
    fake.with_account(|a| a.refuse_positions = true);
    let mut config = RuntimeConfig::new(
        fake.env(),
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    // No full read, which clears every error, may come to the rescue.
    config.safety_poll = Duration::from_secs(3_600);
    let runtime = BrokerRuntime::start(&BingxPerp, fake::credentials(), config);
    wait(&runtime, "refused", |s| s.last_error.is_some());
    fake.with_account(|a| a.refuse_positions = false);
    wait(&runtime, "read again", |s| {
        runtime.want_positions();
        s.positions_ms.is_some() && s.last_error.is_none()
    });
}

/// The row BingX's own reference gives for `fillHistory`.
#[test]
fn the_fill_row_in_bingxs_reference_is_read() {
    let row = json!({"symbol": "BTC-USDC", "qty": "0.0001", "quoteQty": "7.5586",
        "role": "taker", "commission": "-0.003779", "commissionAsset": "USDC",
        "price": "75586.05", "orderId": "2085388523196895233", "tradeId": "1110873278",
        "filledTime": "2026-08-06T23:32:23.000+08:00", "clientOrderID": "",
        "realisedPNL": "0.00000000", "side": "BUY", "positionSide": "LONG"});
    let fill = super::mapping::fill_from(&serde_json::from_value(row).expect("row")).expect("fill");
    assert_eq!(fill.time_ms, 1_786_030_343_000);
    assert_eq!(fill.side, Side::Buy);
    assert_eq!(fill.fee, Decimal::new(3_779, 6));
}
