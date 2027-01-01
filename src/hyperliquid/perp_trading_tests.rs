//! Trading perpetuals, against the fake endpoints. Nothing here reaches a network.

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::fake::{
    ACCOUNT, API_WALLET_KEY, HyperliquidExchange, MARKET, SUB_ACCOUNT, TESTNET_BTC, credentials,
};
use super::{
    FIELD_ACCOUNT, FIELD_API_WALLET_KEY, HyperliquidPerpTestnet, PERP_TESTNET_DESCRIPTOR, PERPS,
    PerpConnection, TESTNET_PERPS,
};
use crate::adapter::{Broker, Connection, MarketRef, ProductResolution};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, OrderPreview};
use crate::model::position::{MarginMode, MarginTerms, PositionSide};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderKind, OrderSize, OrderStatus, OrderType, PositionEffect,
    ProductId, Side, TimeInForce, TriggerRole,
};
use crate::secret::Credentials;
use crate::testing::conformance::Exchange as _;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &HyperliquidExchange) -> PerpConnection {
    PerpConnection::open(&PERPS, &credentials(), &exchange.env()).expect("connect")
}

fn id() -> ClientOrderId {
    ClientOrderId::new("00000000-0000-4000-8000-0000000000aa")
}

fn draft(coin: &str, side: Side, kind: OrderKind, reduce_only: bool) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(coin),
        side,
        kind,
        reduce_only,
        approved: Default::default(),
    }
}

fn market(coin: &str, side: Side, size: &str, reduce_only: bool) -> OrderDraft {
    let size = OrderSize::Base(d(size));
    draft(coin, side, OrderKind::Market { size }, reduce_only)
}

fn limit(side: Side, size: &str, price: &str) -> OrderDraft {
    let kind = OrderKind::Limit {
        base_size: d(size),
        price: d(price),
        tif: TimeInForce::GoodTilCancelled,
        post_only: false,
    };
    draft("BTC", side, kind, false)
}

fn trigger(side: Side, size: &str, price: &str, role: TriggerRole) -> OrderDraft {
    let kind = OrderKind::Trigger {
        base_size: d(size),
        trigger_price: d(price),
        role,
    };
    draft("BTC", side, kind, true)
}

fn hold(exchange: &HyperliquidExchange, coin: &str, size: &str) {
    exchange.rest.with_state(|s| {
        s.positions.insert(
            coin.to_owned(),
            super::fake::FakePosition {
                size: d(size),
                entry: d("80000"),
            },
        )
    });
}

fn last_order(exchange: &HyperliquidExchange) -> Value {
    exchange
        .rest
        .with_state(|s| s.actions.last().unwrap()["action"]["orders"][0].clone())
}

fn codes(preview: &OrderPreview) -> Vec<&str> {
    preview
        .problems
        .iter()
        .filter_map(|p| p.code.as_deref())
        .collect()
}

/// Hyperliquid's own market and a builder's, whose exchange is asked and numbered by itself.
#[test]
fn the_real_networks_perpetuals_pass_both_conformance_suites() {
    use super::fake::PerpExchange;
    use crate::testing::{conformance, margin_conformance};
    for market in ["BTC", "xyz:TSLA"] {
        conformance::run_all(|| Box::new(PerpExchange::on_mainnet(market)));
        margin_conformance::run_all(|| Box::new(PerpExchange::on_mainnet(market)));
    }
}

#[test]
fn the_test_networks_perpetuals_pass_both_conformance_suites() {
    use super::fake::PerpExchange;
    use crate::testing::{conformance, margin_conformance};
    conformance::run_all(|| Box::new(PerpExchange::start()));
    margin_conformance::run_all(|| Box::new(PerpExchange::start()));
}

/// Every order that is over at once has to say that it only closes; one that waits is warned of.
#[test]
fn an_order_that_closes_at_once_has_to_be_reduce_only() {
    let exchange = HyperliquidExchange::start();
    hold(&exchange, "BTC", "0.3");
    let connection = connect(&exchange);
    let problems = |draft: &OrderDraft| {
        let preview = connection.preview(draft).unwrap();
        codes(&preview).contains(&"NOT_REDUCE_ONLY")
    };
    let at_once = |side, size| {
        let mut draft = limit(side, size, "90000");
        let OrderKind::Limit { tif, .. } = &mut draft.kind else {
            unreachable!()
        };
        *tif = TimeInForce::ImmediateOrCancel;
        draft
    };
    for size in ["0.1", "0.3"] {
        assert!(problems(&market("BTC", Side::Sell, size, false)));
        assert!(problems(&at_once(Side::Sell, size)));
        assert!(!problems(&market("BTC", Side::Sell, size, true)));
        assert!(!problems(&limit(Side::Sell, size, "95000")));
    }
    // One that is larger opens the rest, and is not a close.
    assert!(!problems(&market("BTC", Side::Sell, "0.4", false)));
    assert!(!problems(&at_once(Side::Buy, "0.1")));
}

/// The test network's venue has an address and a signature of its own. An action of its never
/// counts on the real network, and nothing it is given can point it there.
#[test]
fn the_test_networks_venue_cannot_reach_the_real_network() {
    let venue = &TESTNET_PERPS;
    assert_eq!(venue.base_url, "https://api.hyperliquid-testnet.xyz");
    assert_eq!(venue.ws_url, "wss://api.hyperliquid-testnet.xyz/ws");
    assert_eq!(venue.chain, super::wallet::Chain::Testnet);
    assert!(!PERP_TESTNET_DESCRIPTOR.real_money && !PERP_TESTNET_DESCRIPTOR.read_only);
    assert!(PERP_TESTNET_DESCRIPTOR.display_name.contains("Testnet"));

    // The fake is the real network here: it takes the signature for a stranger's.
    let exchange = HyperliquidExchange::start();
    let connection = HyperliquidPerpTestnet
        .connect(&credentials(), &exchange.env())
        .unwrap();
    let refused = connection.place(&limit(Side::Buy, "0.001", "80000"), &id());
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Auth);
    assert!(exchange.order_ids().is_empty());
}

/// `BTC` has another number on each network; an order names the one its own network gives it.
#[test]
fn a_market_is_numbered_by_the_list_of_its_own_network() {
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| s.testnet = true);
    let connection = HyperliquidPerpTestnet
        .connect(&credentials(), &exchange.env())
        .unwrap();
    connection
        .place(&limit(Side::Buy, "0.001", "80000"), &id())
        .unwrap();
    assert_eq!(last_order(&exchange)["a"], json!(TESTNET_BTC));
    // Builders' markets are neither listed there nor matched with a chart.
    let tesla = ProductId::new("xyz:TSLA");
    assert!(connection.product(&tesla).is_err());
    let chart = |symbol: &str| MarketRef {
        source: "hyperliquid".to_owned(),
        symbol: symbol.to_owned(),
    };
    assert_eq!(
        HyperliquidPerpTestnet.resolve_market(&chart("xyz:TSLA")),
        ProductResolution::Unrecognised
    );
    assert_eq!(
        HyperliquidPerpTestnet.resolve_market(&chart("BTC")),
        ProductResolution::Market(ProductId::new("BTC"))
    );
    assert_eq!(exchange.rest.count("allPerpMetas"), 0);
}

#[test]
fn a_builders_market_is_traded_under_its_number_only_where_the_lists_agree() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    connection
        .place(&market("xyz:TSLA", Side::Buy, "0.01", false), &id())
        .unwrap();
    assert_eq!(last_order(&exchange)["a"], json!(110_000));
    let preview = connection
        .preview(&market("xyz:TSLA", Side::Buy, "0.01", false))
        .unwrap();
    assert_eq!(preview.fees, None, "its fee is not known");
    assert!(preview.warnings.iter().any(|w| w.contains("builder")));

    // The two lists put another exchange in that place: no number is sure.
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| {
        s.answers.insert(
            "perpDexs".to_owned(),
            (200, json!([null, {"name": "flx"}, {"name": "xyz"}])),
        )
    });
    let connection = connect(&exchange);
    let spec = connection.product(&ProductId::new("xyz:TSLA")).unwrap();
    assert!(connection.capabilities(&spec).blocked_reason().is_some());
    let refused = connection.place(&market("xyz:TSLA", Side::Buy, "0.01", false), &id());
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Unsupported);
    // Hyperliquid's own need no such list.
    let spec = connection.product(&ProductId::new("BTC")).unwrap();
    assert!(connection.capabilities(&spec).allows_reduce_only());
}

#[test]
fn a_preview_says_what_the_order_does_and_what_margin_it_needs() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let position = |draft: &OrderDraft| {
        let preview = connection.preview(draft).unwrap();
        assert!(preview.is_acceptable(), "{:?}", preview.problems);
        assert_eq!(preview.order_total, None, "nothing is bought");
        preview.position.unwrap()
    };
    let opens = position(&limit(Side::Buy, "0.1", "80000"));
    assert_eq!((opens.before, opens.effect), (None, PositionEffect::Opens));
    assert_eq!(opens.notional, Some(d("8000")));
    let terms = MarginTerms {
        leverage: 20,
        mode: MarginMode::Cross,
    };
    assert_eq!(opens.terms, Some(terms));
    // At the mark price, 90,000: 0.1 x 90000 / 20.
    assert_eq!(opens.margin, Some(d("450")));
    assert_eq!(opens.settle_asset, "USDC");

    hold(&exchange, "BTC", "0.3");
    let grows = position(&limit(Side::Buy, "0.1", "80000"));
    assert_eq!(grows.before, Some((PositionSide::Long, d("0.3"))));
    assert_eq!(grows.effect, PositionEffect::Increases);
    let part = position(&market("BTC", Side::Sell, "0.1", true));
    assert_eq!((part.effect, part.margin), (PositionEffect::Reduces, None));
    let whole = position(&market("BTC", Side::Sell, "0.3", true));
    assert_eq!(whole.effect, PositionEffect::Closes);
    // Only what is left after closing asks for margin.
    let flips = position(&market("BTC", Side::Sell, "0.4", false));
    assert_eq!(
        (flips.effect, flips.margin),
        (PositionEffect::Flips, Some(d("450")))
    );
    assert!(exchange.rest.with_state(|s| s.actions.is_empty()));
}

/// What the exchange states as possible holds whatever kind of account it is; nothing is added up
/// here from balances.
#[test]
fn an_order_the_margin_does_not_allow_is_told_from_the_exchanges_own_figures() {
    let exchange = HyperliquidExchange::start();
    exchange.rest.with_state(|s| {
        s.equity = Some(d("900"));
        s.mode = Some("unifiedAccount".to_owned());
    });
    let connection = connect(&exchange);
    // 900 x 20 / 90000 = 0.2 on one side, 0.3 on the other. Which is which is not documented.
    let preview = |size: &str| {
        connection
            .preview(&market("BTC", Side::Buy, size, false))
            .unwrap()
    };
    assert!(preview("0.2").is_acceptable() && preview("0.2").warnings.len() == 1);
    let unsure = preview("0.25");
    assert!(unsure.is_acceptable());
    assert!(
        unsure
            .warnings
            .iter()
            .any(|w| w.contains("0.2 as the most"))
    );
    assert_eq!(codes(&preview("0.35")), ["INSUFFICIENT_MARGIN"]);
    // Closing takes no margin.
    hold(&exchange, "BTC", "3");
    let close = connection
        .preview(&market("BTC", Side::Sell, "2", true))
        .unwrap();
    assert!(close.is_acceptable());

    // Without the figures it says that it does not know.
    exchange.rest.with_state(|s| {
        s.answers.insert(
            "activeAssetData".to_owned(),
            (
                200,
                json!({"coin": "BTC", "leverage": {"type": "cross", "value": 20}}),
            ),
        )
    });
    let blind = connection
        .preview(&market("BTC", Side::Buy, "0.1", false))
        .unwrap();
    assert_eq!(blind.position.unwrap().margin, None);
    assert!(blind.warnings.iter().any(|w| w.contains("did not say")));
}

/// A small trade in an account with one balance for spot and perpetuals: 14.29 USDC, twice leveraged
/// with margin of its own.
#[test]
fn a_small_position_in_a_unified_account_is_opened_protected_and_closed() {
    let exchange = HyperliquidExchange::start_play();
    exchange.command("unified 14.29");
    exchange.command("price BTC 48600");
    let connection = connect(&exchange);
    let btc = ProductId::new("BTC");
    let free = || {
        let margin = connection.margin().unwrap();
        assert_eq!((margin.len(), margin[0].equity), (1, None));
        assert_eq!(margin[0].asset, "USDC");
        margin[0].available_margin.unwrap()
    };
    assert_eq!(free(), d("14.29"), "the one balance, not the empty one");
    let terms = MarginTerms {
        leverage: 2,
        mode: MarginMode::Isolated,
    };
    connection.set_leverage(&btc, &terms).unwrap();
    // 14.29 x 2 / 48600.
    let most = connection.market_margin(&btc).unwrap().max_order.unwrap();
    assert_eq!(most, (d("0.00059"), d("0.00059")));

    let open = market("BTC", Side::Buy, "0.00025", false);
    let preview = connection.preview(&open).unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    let position = preview.position.unwrap();
    assert_eq!(position.margin, Some(d("6.075")));
    assert_eq!(position.terms, Some(terms));
    connection.place(&open, &id()).unwrap();
    let held = connection.positions_in(&btc).unwrap();
    assert_eq!((held.len(), held[0].size), (1, d("0.00025")));
    assert_eq!(held[0].margin_mode, Some(MarginMode::Isolated));
    // What the position takes is held, and the fee is gone.
    let left = free();
    assert!(left > d("8.2") && left < d("8.215"), "{left}");

    let order = |n: u32| ClientOrderId::new(format!("00000000-0000-4000-8000-{n:012}"));
    let stop = |size, price, role| trigger(Side::Sell, size, price, role);
    // For the whole position, whatever it is worth where it triggers.
    for (n, price, role) in [
        (1, "39000", TriggerRole::StopLoss),
        (2, "53000", TriggerRole::TakeProfit),
    ] {
        let whole = stop("0.00025", price, role);
        let preview = connection.preview(&whole).unwrap();
        assert!(preview.is_acceptable(), "{:?}", preview.problems);
        assert_eq!(preview.warnings.len(), 1, "{:?}", preview.warnings);
        connection.place(&whole, &order(n)).unwrap();
    }
    let part = stop("0.0001", "39000", TriggerRole::StopLoss);
    let warned = connection.preview(&part).unwrap();
    assert!(warned.is_acceptable() && warned.warnings[1].contains("only a part"));

    // A part worth less than 10 is refused by the exchange, so it is not sent.
    let half = market("BTC", Side::Sell, "0.00012", true);
    let preview = connection.preview(&half).unwrap();
    assert_eq!(codes(&preview), ["BELOW_MINIMUM"]);
    assert!(
        preview.problems[0]
            .text
            .contains("whole position can be closed")
    );
    assert!(connection.place(&half, &order(3)).is_err());
    // One worth more is not, and what it leaves can be closed though it is worth 1.46.
    let most_of_it = market("BTC", Side::Sell, "0.00022", true);
    assert!(connection.preview(&most_of_it).unwrap().is_acceptable());
    connection.place(&most_of_it, &order(4)).unwrap();
    let rest = market("BTC", Side::Sell, "0.00003", true);
    let preview = connection.preview(&rest).unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    connection.place(&rest, &order(5)).unwrap();
    assert!(connection.positions_in(&btc).unwrap().is_empty());
    let waiting = |s: &mut super::fake::State| s.orders.iter().any(|o| o.status == "open");
    assert!(!exchange.rest.with_state(waiting), "the stops end with it");
    assert!(free() > d("14.2"), "the margin is back");
}

#[test]
fn a_close_is_sent_as_an_order_that_can_only_reduce() {
    let exchange = HyperliquidExchange::start();
    hold(&exchange, "BTC", "0.3");
    let connection = connect(&exchange);
    let draft = market("BTC", Side::Sell, "0.3", true);
    let placed = connection.place(&draft, &id()).unwrap();
    let sent = last_order(&exchange);
    assert_eq!(sent["r"], json!(true));
    assert_eq!(sent["b"], json!(false));
    assert_eq!(sent["s"], "0.3");
    assert_eq!(sent["p"], "85505", "5% below the middle, on the step");
    assert_eq!(sent["t"], json!({"limit": {"tif": "Ioc"}}));
    let order = connection.order(&placed.order_id).unwrap();
    assert_eq!(order.status, OrderStatus::Filled);
    assert!(connection.positions().unwrap().is_empty());
    // An order that opens does not say so.
    connection
        .place(
            &market("BTC", Side::Buy, "0.1", false),
            &ClientOrderId::new("00000000-0000-4000-8000-0000000000ab"),
        )
        .unwrap();
    assert_eq!(last_order(&exchange)["r"], json!(false));
}

#[test]
fn protection_waits_for_the_price_and_is_cancelled_like_any_order() {
    let exchange = HyperliquidExchange::start();
    hold(&exchange, "BTC", "0.3");
    let connection = connect(&exchange);
    let stop = trigger(Side::Sell, "0.3", "85000", TriggerRole::StopLoss);
    let preview = connection.preview(&stop).unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.quote_size, Some(d("25500")));
    assert_eq!(preview.estimated_average_price, None);
    assert!(
        preview.warnings[0].contains("76500 USDC"),
        "{:?}",
        preview.warnings
    );

    let placed = connection.place(&stop, &id()).unwrap();
    let sent = last_order(&exchange);
    assert_eq!(sent["r"], json!(true));
    assert_eq!(
        sent["t"],
        json!({"trigger": {"isMarket": true, "triggerPx": "85000", "tpsl": "sl"}})
    );
    let order = connection.open_orders().unwrap().remove(0);
    assert_eq!(order.order_type, OrderType::StopMarket);
    assert_eq!(order.stop_price, Some(d("85000")));
    assert_eq!(order.limit_price, None);
    // Found by the id it was sent under, whatever state it is in.
    let found = connection.find_by_client_id(&id(), 0).unwrap().unwrap();
    assert_eq!(found.id, placed.order_id);
    let outcome = connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .unwrap();
    assert_eq!(outcome[0].outcome, CancelOutcome::Requested);
    assert!(connection.open_orders().unwrap().is_empty());
    let ended = connection.find_by_client_id(&id(), 0).unwrap().unwrap();
    assert_eq!(ended.status, OrderStatus::Cancelled);
}

#[test]
fn protection_on_the_wrong_side_of_the_price_is_refused_in_the_preview() {
    let exchange = HyperliquidExchange::start();
    hold(&exchange, "BTC", "0.3");
    let connection = connect(&exchange);
    use TriggerRole::{StopLoss, TakeProfit};
    // The mark price is 90,000. A long is protected below it and takes its profit above.
    for (price, role, problems) in [
        ("85000", StopLoss, &[][..]),
        ("95000", TakeProfit, &[]),
        ("95000", StopLoss, &["TRIGGER_PASSED"]),
        ("90000", StopLoss, &["TRIGGER_PASSED"]),
        ("85000", TakeProfit, &["TRIGGER_PASSED"]),
    ] {
        let preview = connection
            .preview(&trigger(Side::Sell, "0.3", price, role))
            .unwrap();
        assert_eq!(codes(&preview), problems, "{role:?} at {price}");
    }
    // More than there is, the wrong side, and nothing at all.
    for (side, size) in [(Side::Sell, "0.4"), (Side::Buy, "0.1")] {
        let role = if side == Side::Sell {
            StopLoss
        } else {
            TakeProfit
        };
        let preview = connection
            .preview(&trigger(side, size, "85000", role))
            .unwrap();
        assert!(codes(&preview).contains(&"REDUCE_ONLY"), "{size}");
    }
}

#[test]
fn leverage_is_changed_by_an_action_of_its_own_and_never_with_an_order() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    let btc = ProductId::new("BTC");
    connection
        .place(&market("BTC", Side::Buy, "0.1", false), &id())
        .unwrap();
    assert_eq!(exchange.rest.count("updateLeverage"), 0);
    let margin = connection.market_margin(&btc).unwrap();
    assert_eq!((margin.max_leverage, margin.terms.leverage), (40, 20));
    assert_eq!(margin.modes, [MarginMode::Cross, MarginMode::Isolated]);
    assert_eq!(margin.mark_price, Some(d("90000")));

    let terms = MarginTerms {
        leverage: 3,
        mode: MarginMode::Isolated,
    };
    connection.set_leverage(&btc, &terms).unwrap();
    let action = exchange
        .rest
        .with_state(|s| s.actions.last().unwrap().clone());
    assert_eq!(
        action["action"],
        json!({"type": "updateLeverage", "asset": 0, "isCross": false, "leverage": 3})
    );
    assert!(action["expiresAfter"].is_u64(), "it ends by itself too");
    assert_eq!(connection.market_margin(&btc).unwrap().terms, terms);

    exchange
        .rest
        .with_state(|s| s.refuse_leverage = Some("Invalid leverage value".into()));
    let refused = connection.set_leverage(&btc, &terms).unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Rejected);
}

#[test]
fn a_leverage_that_cannot_be_read_is_an_error_and_not_a_guess() {
    let exchange = HyperliquidExchange::start();
    let connection = connect(&exchange);
    for answer in [
        json!({"coin": "ETH", "leverage": {"type": "cross", "value": 20}}),
        json!({"coin": "BTC", "leverage": {"type": "other", "value": 20}}),
        json!({"coin": "BTC", "leverage": {"type": "cross"}}),
        Value::Null,
    ] {
        exchange.rest.with_state(|s| {
            s.answers
                .insert("activeAssetData".to_owned(), (200, answer.clone()))
        });
        let read = connection.market_margin(&ProductId::new("BTC"));
        assert!(read.is_err(), "{answer}");
        let order = connection.preview(&market("BTC", Side::Buy, "0.1", false));
        assert!(order.is_err(), "no preview without it: {answer}");
    }
    // Closing and protecting need none of it. The mark price is then the position's own.
    hold(&exchange, "BTC", "0.3");
    let close = market("BTC", Side::Sell, "0.3", true);
    let preview = connection.preview(&close).unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    let position = preview.position.unwrap();
    assert_eq!(position.effect, PositionEffect::Closes);
    assert_eq!((position.terms, position.margin), (None, None));
    let late = trigger(Side::Sell, "0.3", "95000", TriggerRole::StopLoss);
    assert_eq!(
        codes(&connection.preview(&late).unwrap()),
        ["TRIGGER_PASSED"]
    );
    connection.place(&close, &id()).unwrap();
    assert!(connection.positions().unwrap().is_empty());
}

/// A long, and a limit sell against it that is not limited to it.
#[test]
fn an_order_that_could_turn_a_position_round_says_so_and_what_else_waits() {
    let exchange = HyperliquidExchange::start();
    hold(&exchange, "BTC", "0.3");
    let connection = connect(&exchange);
    let warning = |draft: &OrderDraft| {
        let warnings = connection.preview(draft).unwrap().warnings;
        warnings.into_iter().find(|w| w.contains("the other way"))
    };
    let bare = limit(Side::Sell, "0.3", "95000");
    let alone = warning(&bare).unwrap();
    assert!(!alone.contains("waiting here"), "{alone}");
    let stop = trigger(Side::Sell, "0.3", "85000", TriggerRole::StopLoss);
    connection.place(&stop, &id()).unwrap();
    assert!(warning(&bare).unwrap().contains("Another order"));
    // Not where it cannot happen: limited to the position, on its own side, or over at once.
    let mut limited = bare.clone();
    limited.reduce_only = true;
    for fine in [
        limited,
        limit(Side::Buy, "0.1", "80000"),
        market("BTC", Side::Sell, "0.1", false),
    ] {
        assert_eq!(warning(&fine), None);
    }
}

#[test]
fn a_sub_accounts_perpetuals_are_traded_through_its_master() {
    let exchange = HyperliquidExchange::start();
    let credentials = Credentials::new()
        .with(FIELD_ACCOUNT, SUB_ACCOUNT)
        .with(FIELD_API_WALLET_KEY, API_WALLET_KEY);
    let connection = PerpConnection::open(&PERPS, &credentials, &exchange.env()).unwrap();
    let btc = ProductId::new("BTC");
    connection
        .place(&market("BTC", Side::Buy, "0.1", false), &id())
        .unwrap();
    let terms = MarginTerms {
        leverage: 4,
        mode: MarginMode::Cross,
    };
    connection.set_leverage(&btc, &terms).unwrap();
    exchange.rest.with_state(|s| {
        assert!(s.actions.iter().all(|a| a["vaultAddress"] == SUB_ACCOUNT));
    });
}

#[test]
fn spot_orders_never_touch_a_position_and_perpetual_orders_never_a_spot_market() {
    let exchange = HyperliquidExchange::start();
    let perps = connect(&exchange);
    let refused = perps.place(&market(MARKET, Side::Buy, "0.1", false), &id());
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Unsupported);
    let spot = super::Hyperliquid
        .connect(&credentials(), &exchange.env())
        .unwrap();
    let mut stop = trigger(Side::Sell, "0.1", "85000", TriggerRole::StopLoss);
    stop.product = ProductId::new(MARKET);
    for draft in [stop, market(MARKET, Side::Sell, "0.1", true)] {
        assert_eq!(
            spot.place(&draft, &id()).unwrap_err().kind,
            ErrorKind::Unsupported
        );
        assert!(spot.preview(&draft).is_err());
    }
    assert_eq!(
        spot.market_margin(&ProductId::new(MARKET))
            .unwrap_err()
            .kind,
        ErrorKind::Unsupported
    );
    assert!(exchange.rest.with_state(|s| s.actions.is_empty()));
    assert_eq!(exchange.account().as_str(), ACCOUNT);
}
