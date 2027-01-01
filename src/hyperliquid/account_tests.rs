//! Connecting and reading, against the fake endpoints.

use std::sync::Arc;

use serde_json::json;

use super::fake::{
    ACCOUNT, API_WALLET, API_WALLET_KEY, HyperliquidExchange, MARKET, NOBODY, STRANGER,
    SUB_ACCOUNT, VAULT, credentials,
};
use super::{FIELD_ACCOUNT, FIELD_API_WALLET_KEY, Hyperliquid, HyperliquidTestnet};
use rust_decimal::Decimal;

use crate::adapter::{Broker, Connection};
use crate::error::{BrokerError, ErrorKind};
use crate::model::orders::{FillFilter, HistoryFilter};
use crate::model::pending::PendingSubmission;
use crate::model::types::{
    AccountId, ClientOrderId, OrderDraft, OrderId, OrderStatus, OrderType, ProductId, Side,
};
use crate::testing::ManualClock;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &HyperliquidExchange) -> Box<dyn Connection> {
    Hyperliquid
        .connect(&credentials(), &exchange.env())
        .expect("connect")
}

fn refused(exchange: &HyperliquidExchange, account: &str, key: &str) -> BrokerError {
    let credentials = credentials()
        .with(FIELD_ACCOUNT, account)
        .with(FIELD_API_WALLET_KEY, key);
    Hyperliquid
        .connect(&credentials, &exchange.env())
        .err()
        .expect("refused")
}

#[test]
fn an_account_and_its_api_wallet_connect_without_signing_anything() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let session = connection.session();
    assert_eq!(session.accounts[0].id, AccountId::new(ACCOUNT));
    assert_eq!(session.accounts[0].label, "0x0000…00aa");
    assert!(session.permissions.can_trade && !session.permissions.can_transfer);
    assert!(exchange.rest.with_state(|s| s.actions.is_empty()));

    // Letter case and spaces do not make another account.
    let shouted = credentials().with(
        FIELD_ACCOUNT,
        format!(" 0x{} ", ACCOUNT[2..].to_uppercase()),
    );
    let again = Hyperliquid.connect(&shouted, &exchange.env()).unwrap();
    assert_eq!(again.session().accounts[0].id, AccountId::new(ACCOUNT));
}

#[test]
fn a_wallets_own_key_is_refused_before_and_after_asking() {
    let exchange = HyperliquidExchange::start();
    // The key of the very address that was entered: known without a request.
    let error = refused(&exchange, API_WALLET, API_WALLET_KEY);
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("API wallet"), "{error}");
    assert!(exchange.rest.with_state(|s| s.requests_seen.is_empty()));

    // A role nobody has heard of says nothing about the key.
    let answer_role = |role: &str| {
        let answer = (200, json!({"role": role}));
        exchange
            .rest
            .with_state(|s| s.answers.insert("userRole".to_owned(), answer));
    };
    answer_role("somethingNew");
    let error = refused(&exchange, ACCOUNT, API_WALLET_KEY);
    assert!(error.to_string().contains("could not be read"), "{error}");

    // The key of some other account's own wallet.
    answer_role("user");
    let error = refused(&exchange, ACCOUNT, API_WALLET_KEY);
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("withdraw"), "{error}");
}

#[test]
fn an_address_that_cannot_be_traded_for_says_why() {
    let exchange = HyperliquidExchange::start();
    for (account, kind, says) in [
        ("", ErrorKind::Invalid, "Enter your account's address"),
        ("0x12", ErrorKind::Invalid, "not a complete address"),
        (
            API_WALLET_KEY,
            ErrorKind::Invalid,
            "private key, not an address",
        ),
        (NOBODY, ErrorKind::Invalid, "no account"),
        (VAULT, ErrorKind::Unsupported, "vault"),
        (STRANGER, ErrorKind::Auth, "another account"),
    ] {
        let error = refused(&exchange, account, API_WALLET_KEY);
        assert_eq!(error.kind, kind, "{account}: {error}");
        assert!(error.to_string().contains(says), "{account}: {error}");
    }
    // The address of the API wallet, entered with some other key.
    let other_key = format!("0x{}", "11".repeat(32));
    let error = refused(&exchange, API_WALLET, &other_key);
    assert!(
        error.to_string().contains("address of an API wallet"),
        "{error}"
    );
}

#[test]
fn a_key_that_is_not_approved_or_has_expired_does_not_connect() {
    let exchange = HyperliquidExchange::start();
    for key in ["", "0x1234"] {
        assert_eq!(refused(&exchange, ACCOUNT, key).kind, ErrorKind::Invalid);
    }
    let unknown = format!("0x{}", "11".repeat(32));
    assert_eq!(refused(&exchange, ACCOUNT, &unknown).kind, ErrorKind::Auth);
    exchange.rest.with_state(|s| s.key_ends_ms = Some(1_000));
    assert_eq!(
        refused(&exchange, ACCOUNT, API_WALLET_KEY).kind,
        ErrorKind::Auth
    );
}

#[test]
fn an_api_wallet_that_is_removed_or_runs_out_is_noticed_while_connected() {
    let exchange = HyperliquidExchange::start();
    let clock = Arc::new(ManualClock::new(0));
    let env = exchange.env().with_clock(clock.clone());
    exchange.rest.with_state(|s| {
        s.key_ends_ms = Some(crate::adapter::Clock::now_ms(clock.as_ref()) + 3_600_000)
    });
    let connection = Hyperliquid.connect(&credentials(), &env).unwrap();
    connection.balances().unwrap();
    let checks = exchange.rest.count("userRole");
    connection.balances().unwrap();
    assert_eq!(exchange.rest.count("userRole"), checks, "not on every read");

    exchange.rest.with_state(|s| s.revoked = true);
    clock.advance(60_000);
    for _ in 0..2 {
        // Said again, not once: whoever reads next must hear it too.
        assert_eq!(connection.balances().unwrap_err().kind, ErrorKind::Auth);
    }
    // A check that gets no answer says nothing about the key.
    exchange.rest.with_state(|s| {
        s.revoked = false;
        s.answers.insert("userRole".to_owned(), (500, json!(null)));
    });
    connection.balances().unwrap();
    // The end of the approval passes, by the exchange's time.
    exchange.rest.with_state(|s| {
        s.answers.clear();
        s.clock_skew_ms = 3_700_000;
    });
    clock.advance(60_000);
    assert_eq!(connection.balances().unwrap_err().kind, ErrorKind::Auth);
}

#[test]
fn balances_are_what_is_free_and_what_is_held() {
    let exchange = HyperliquidExchange::start();
    let balances = connect(&exchange).balances().unwrap();
    let shown: Vec<(&str, Decimal, Decimal)> = balances
        .iter()
        .map(|b| (b.asset.as_str(), b.available, b.held))
        .collect();
    assert_eq!(
        shown,
        [("USDC", d("10000.0"), d("0")), ("UBTC", d("0.5"), d("0.1")),],
        "an asset the account no longer has is not listed"
    );
}

#[test]
fn markets_are_read_by_their_numbers_not_by_their_place_in_the_list() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let products = connection.products().unwrap();
    let names: Vec<&str> = products.iter().map(|p| p.display_name.as_str()).collect();
    // The pair whose token is not listed is left out.
    assert_eq!(names, ["PURR/USDC", "UBTC/USDC", "HYPE/USDC"]);
    let hype = connection.product(&ProductId::new("@107")).unwrap();
    assert_eq!(hype.price_increment, d("0.001"));
    // No middle price: the step is that of the mark price.
    let btc = connection.product(&ProductId::new(MARKET)).unwrap();
    assert_eq!(
        (btc.price_increment, btc.base_increment),
        (d("1"), d("0.00001"))
    );
    let missing = connection.product(&ProductId::new("@9")).unwrap_err();
    assert_eq!(missing.kind, ErrorKind::Unsupported);
    assert_eq!(
        exchange.rest.count("spotMetaAndAssetCtxs"),
        1,
        "one list serves them all"
    );
}

#[test]
fn a_quote_is_the_top_of_the_book_with_the_exchanges_time() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let quote = connection.quote(&ProductId::new(MARKET)).unwrap();
    assert_eq!((quote.bid, quote.ask), (Some(d("89999")), Some(d("90010"))));
    assert!(quote.time_ms > 0);
    let empty = connection.quote(&ProductId::new("PURR/USDC")).unwrap_err();
    assert_eq!(empty.kind, ErrorKind::NotFound);
    let asked = exchange.rest.count("l2Book");
    assert!(connection.quote(&ProductId::new("@9")).is_err());
    assert_eq!(
        exchange.rest.count("l2Book"),
        asked,
        "an unknown market is not asked for"
    );
}

/// Hyperliquid lists spot orders and perpetuals together.
#[test]
fn perpetuals_and_outcomes_do_not_show_among_spot_orders_and_trades() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let row = |coin: &str, oid: u64| {
        json!({"coin": coin, "side": "B", "limitPx": "1", "sz": "20", "origSz": "20", "oid": oid,
            "timestamp": 5, "orderType": "Limit", "tif": "Gtc", "isTrigger": false})
    };
    let fill = |coin: &str, tid: u64| {
        json!({"coin": coin, "px": "2", "sz": "3", "side": "A", "time": 7, "oid": 1, "tid": tid,
            "fee": "0", "feeToken": "USDC"})
    };
    exchange.rest.with_state(|s| {
        s.extra_orders.insert(
            String::new(),
            vec![row("BTC", 1), row("@107", 2), row("#10", 3)],
        );
        s.fills = vec![fill("ETH", 1), fill("@107", 2), fill("xyz:TSLA", 3)];
    });
    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, OrderId::new("2"));
    let fills = connection.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(fills.items.len(), 1);
    assert_eq!(fills.items[0].product, ProductId::new("@107"));
    // Nor by its number.
    assert_eq!(
        connection.order(&OrderId::new("1")).unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[test]
fn an_open_order_that_cannot_be_read_fails_the_list() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| {
        s.extra_orders
            .insert(String::new(), vec![json!({"coin": "@107", "oid": 9})]);
    });
    assert_eq!(
        connection.open_orders().unwrap_err().kind,
        ErrorKind::Invalid
    );
}

#[test]
fn trades_come_in_pages_and_only_the_news_is_asked_for() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let fill = |tid: i64, time: i64| {
        json!({"coin": MARKET, "px": "90000", "sz": "0.001", "side": "B", "time": time, "oid": 1,
            "tid": tid, "crossed": false, "fee": "0.01", "feeToken": "USDC"})
    };
    // Three to a millisecond.
    exchange
        .rest
        .with_state(|s| s.fills = (0..10).map(|n| fill(n, 100 + n / 3)).collect());
    let filter = FillFilter {
        limit: 4,
        ..FillFilter::default()
    };
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = connection.fills(&filter, cursor.as_deref()).unwrap();
        seen.extend(page.items.into_iter().map(|f| (f.time_ms, f.id)));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 10);
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    sorted.reverse();
    assert_eq!(seen, sorted, "newest first, each once");
    assert_eq!(exchange.rest.count("userFills"), 1);

    exchange.rest.with_state(|s| s.fills.push(fill(77, 103)));
    let news = connection.fills(&filter, None).unwrap();
    assert!(news.items.iter().any(|f| f.id.contains(":77:")));
    assert_eq!(exchange.rest.count("userFills"), 1);
    assert_eq!(exchange.rest.count("userFillsByTime"), 1);
    assert!(connection.fills(&filter, Some("nonsense")).is_err());

    // So many at once that the answer stops short of now: the newest are read instead.
    exchange
        .rest
        .with_state(|s| s.fills.extend((0..2_100).map(|n| fill(1_000 + n, 200 + n))));
    let newest = connection.fills(&filter, None).unwrap();
    assert_eq!(newest.items[0].time_ms, 200 + 2_099);
    assert_eq!(exchange.rest.count("userFills"), 2);
}

#[test]
fn past_orders_are_listed_once_as_they_ended() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let draft = crate::testing::conformance::Exchange::draft(&exchange);
    let mut ids = Vec::new();
    for n in 0..5 {
        let id = ClientOrderId::new(format!("00000000-0000-4000-8000-00000000000{n}"));
        ids.push(connection.place(&draft, &id).unwrap().order_id);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    exchange.rest.set_order(&ids[0].0, "FILLED", "0.001");
    exchange.rest.set_order(&ids[1].0, "CANCELLED", "0.0004");
    exchange.rest.set_order(&ids[2].0, "CANCELLED", "0");
    let page = |limit, cursor: Option<&str>| {
        let filter = HistoryFilter {
            limit,
            ..HistoryFilter::default()
        };
        connection.order_history(&filter, cursor).unwrap()
    };
    let all = page(0, None);
    let shown: Vec<_> = all.items.iter().map(|o| o.id.clone()).collect();
    assert_eq!(shown, [ids[2].clone(), ids[1].clone(), ids[0].clone()]);
    assert_eq!(all.items[1].status, OrderStatus::Cancelled);
    assert_eq!(all.items[1].filled_size, d("0.0004"));
    let first = page(2, None);
    let second = page(2, first.next_cursor.as_deref());
    assert_eq!((first.items.len(), second.items.len()), (2, 1));
    assert_eq!(second.next_cursor, None);
    let filled = HistoryFilter {
        statuses: vec![OrderStatus::Filled],
        ..HistoryFilter::default()
    };
    assert_eq!(
        connection.order_history(&filled, None).unwrap().items.len(),
        1
    );
}

/// A record of an order that was signed a minute before `ends`, on the exchange's clock.
fn recorded(draft: &OrderDraft, id: &str, ends: Option<i64>) -> PendingSubmission {
    PendingSubmission {
        broker: super::ID,
        account: AccountId::new(ACCOUNT),
        client_id: ClientOrderId::new(id),
        draft: draft.clone(),
        created_ms: 0,
        expires_ms: ends,
    }
}

#[test]
fn an_order_is_found_by_the_id_it_was_sent_under_and_missed_only_for_sure() {
    let exchange = HyperliquidExchange::start();
    let clock = Arc::new(ManualClock::new(0));
    let env = exchange.env_at(clock.clone());
    let connection = Hyperliquid.connect(&credentials(), &env).unwrap();
    let draft = crate::testing::conformance::Exchange::draft(&exchange);
    let ends = connection.order_deadline_ms();
    let entry = recorded(&draft, "00000000-0000-4000-8000-00000000abcd", ends);
    let find = |entry: &PendingSubmission| connection.find_pending(entry, 0).unwrap();
    assert_eq!(find(&entry), None);
    connection.place(&draft, &entry.client_id).unwrap();
    let found = find(&entry).unwrap();
    assert_eq!(found.client_id, Some(entry.client_id.clone()));

    // The lookup by id lags. While the exchange could still take the order nothing is concluded
    // from that...
    exchange.rest.with_state(|s| s.miss_client_lookup = true);
    assert_eq!(find(&entry), None);
    // ...and before "never placed" may be concluded, the lists are read.
    clock.advance(110_000);
    assert!(find(&entry).is_some());
    exchange.rest.set_order(&found.id.0, "CANCELLED", "0");
    assert_eq!(find(&entry).unwrap().status, OrderStatus::Cancelled);
    // A record without an end is searched for at once, and further back.
    let old = recorded(&draft, &entry.client_id.0, None);
    assert!(find(&old).is_some());
}

/// An account so active that the exchange has already forgotten the order: neither its id nor the
/// list of past orders knows it.
#[test]
fn an_order_the_exchange_has_forgotten_is_told_by_its_trades() {
    let exchange = HyperliquidExchange::start();
    let clock = Arc::new(ManualClock::new(0));
    let env = exchange.env_at(clock.clone());
    let connection = Hyperliquid.connect(&credentials(), &env).unwrap();
    let draft = crate::testing::conformance::Exchange::draft(&exchange);
    let ends = connection.order_deadline_ms().unwrap();
    let entry = |id: &str| recorded(&draft, id, Some(ends));
    let (traded, idle) = (
        entry("00000000-0000-4000-8000-00000000abcd"),
        entry("00000000-0000-4000-8000-00000000beef"),
    );
    // From when its trades and states are looked for.
    let since = ends - 120_000;
    let placed = connection.place(&draft, &traded.client_id).unwrap();
    connection.place(&draft, &idle.client_id).unwrap();
    let ids = crate::testing::conformance::Exchange::order_ids(&exchange);
    exchange.rest.set_order(&ids[0], "CANCELLED", "0.0004");
    exchange.rest.set_order(&ids[1], "CANCELLED", "0");
    let row = |changed: i64| {
        json!({"order": {"coin": MARKET, "side": "B", "limitPx": "1", "sz": "20", "origSz": "20",
            "oid": 1, "timestamp": 5}, "status": "canceled", "statusTimestamp": changed})
    };
    let list = |rows: Vec<serde_json::Value>| {
        exchange.rest.with_state(|s| {
            s.miss_client_lookup = true;
            s.answers
                .insert("historicalOrders".to_owned(), (200, json!(rows)));
        });
    };
    list(vec![row(since + 30_000); 2_000]);
    // Young: nothing is concluded, and nothing dear is read.
    let asked = exchange.rest.count("historicalOrders");
    assert_eq!(connection.find_pending(&idle, 0).unwrap(), None);
    assert_eq!(exchange.rest.count("historicalOrders"), asked);

    clock.advance(110_000);
    let found = connection.find_pending(&traded, 0).unwrap().unwrap();
    assert_eq!(found.id, placed.order_id);
    assert_eq!(found.filled_size, d("0.0004"));
    assert_eq!(found.status, OrderStatus::Cancelled, "the rest is gone");
    assert_eq!(found.average_price, Some(d("90000")));
    // Not open, no trade: it did nothing, and it can do nothing any more.
    assert_eq!(connection.find_pending(&idle, 0).unwrap(), None);

    // More trades than are gone through: no answer, never "not placed".
    let fill = |n: i64| {
        json!({"coin": MARKET, "px": "1", "sz": "1", "side": "B", "time": since + 1 + n, "oid": 9,
            "tid": n, "fee": "0", "feeToken": "USDC"})
    };
    exchange
        .rest
        .with_state(|s| s.fills = (0..12_000).map(fill).collect());
    let unsure = connection.find_pending(&idle, 0).unwrap_err();
    assert_eq!(unsure.kind, ErrorKind::Transient);
    // The list reaches back after all: by when a state changed, not by the age of an order in it.
    let mut rows = vec![row(since + 30_000); 1_999];
    rows.push(row(since - 1_000));
    list(rows);
    assert_eq!(connection.find_pending(&idle, 0).unwrap(), None);
}

#[test]
fn an_answer_that_is_none_is_not_no_such_order() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let id = ClientOrderId::new("00000000-0000-4000-8000-00000000abcd");
    for (status, answer) in [(200, json!({"status": "busy"})), (500, json!(null))] {
        exchange.rest.with_state(|s| {
            s.answers.insert("orderStatus".to_owned(), (status, answer));
        });
        assert!(connection.find_by_client_id(&id, 0).is_err());
        let error = connection.order(&OrderId::new("5")).unwrap_err();
        assert_ne!(error.kind, ErrorKind::NotFound, "{error:?}");
    }
}

#[test]
fn a_blocked_connection_is_not_called_a_missing_permission() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| {
        s.answers
            .insert("frontendOpenOrders".to_owned(), (403, json!("blocked")));
    });
    let error = connection.open_orders().unwrap_err();
    assert!(error.to_string().contains("region"), "{error}");
}

#[test]
fn the_fee_rates_are_the_accounts_spot_rates() {
    let exchange = HyperliquidExchange::start();
    let fees = connect(&exchange).fee_summary().unwrap();
    assert_eq!(fees.maker_rate, Some(d("0.0004")));
    assert_eq!(fees.taker_rate, Some(d("0.0007")));
}

#[test]
fn a_sub_account_is_traded_through_its_master_and_the_test_network_by_its_own_signature() {
    let exchange = HyperliquidExchange::start();
    let draft = crate::testing::conformance::Exchange::draft(&exchange);
    let sub = credentials().with(FIELD_ACCOUNT, SUB_ACCOUNT);
    let connection = Hyperliquid.connect(&sub, &exchange.env()).unwrap();
    assert_eq!(
        connection.session().accounts[0].id,
        AccountId::new(SUB_ACCOUNT)
    );
    assert!(
        connection.session().accounts[0]
            .label
            .starts_with("Sub-account")
    );
    let id = |n: u8| ClientOrderId::new(format!("00000000-0000-4000-8000-0000000000{n:02}"));
    connection.place(&draft, &id(1)).unwrap();
    let sent = exchange.rest.with_state(|s| s.actions[0].clone());
    assert_eq!(sent["vaultAddress"], SUB_ACCOUNT);

    let test = HyperliquidTestnet
        .connect(&credentials(), &exchange.env())
        .unwrap();
    // Signed for the test network: worth nothing on this one, and the reverse.
    assert_eq!(
        test.place(&draft, &id(2)).unwrap_err().kind,
        ErrorKind::Auth
    );
    exchange.rest.with_state(|s| s.testnet = true);
    test.place(&draft, &id(3)).unwrap();
    assert!(connection.place(&draft, &id(4)).is_err());
}

#[test]
fn orders_placed_elsewhere_show_with_their_kind() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    exchange.rest.with_state(|s| {
        s.extra_orders.insert(
            String::new(),
            vec![
                json!({"coin": "@107", "side": "A", "limitPx": "59", "sz": "1", "origSz": "1",
                "oid": 4, "timestamp": 5, "orderType": "Stop Limit", "tif": null,
                "isTrigger": true, "triggerPx": "60", "triggerCondition": "Price below 60"}),
            ],
        );
    });
    let stop = &connection.open_orders().unwrap()[0];
    assert_eq!(
        (stop.order_type, stop.side),
        (OrderType::StopLimit, Side::Sell)
    );
    assert_eq!(stop.stop_price, Some(d("60")));
}

/// Setting this computer's clock back must not put off the next look at the API wallet, nor the next
/// read of the fee rates, by as much.
#[test]
fn a_clock_that_is_set_back_holds_up_neither_the_key_check_nor_the_fee_rates() {
    let exchange = HyperliquidExchange::start();
    let clock = Arc::new(ManualClock::new(0));
    let env = exchange.env_at(clock.clone());
    let connection = Hyperliquid.connect(&credentials(), &env).unwrap();
    let draft = crate::testing::conformance::Exchange::draft(&exchange);
    let fees = || connection.preview(&draft).unwrap().fees.expect("a fee");
    let before = fees();
    clock.set_ahead(-3_600_000);
    exchange.rest.with_state(|s| {
        s.revoked = true;
        let rates = json!({"userSpotCrossRate": "0.0014", "userSpotAddRate": "0.0008"});
        s.answers.insert("userFees".to_owned(), (200, rates));
    });
    clock.advance(11 * 60_000);
    assert_eq!(connection.balances().unwrap_err().kind, ErrorKind::Auth);
    assert_eq!(fees(), before * Decimal::TWO);
}

/// Without the exchange's own time an order would be dated by this computer's clock.
#[test]
fn an_exchange_that_states_no_time_is_not_connected_to() {
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| {
        let state = json!({"assetPositions": [],
            "marginSummary": {"accountValue": "0.0", "totalMarginUsed": "0.0"}});
        s.answers
            .insert("clearinghouseState".to_owned(), (200, state));
    });
    let refused = Hyperliquid.connect(&credentials(), &exchange.env());
    let error = refused.err().expect("no session");
    assert!(error.to_string().contains("what time"), "{error}");
}
