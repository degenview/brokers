use super::*;
use crate::error::ErrorKind;
use crate::hyperliquid::wire::OrderStateDto;
use crate::model::types::TriggerRole;
use serde_json::{Value, json};

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn listing() -> Listing {
    Listing {
        asset: 10_107,
        base: "HYPE".to_owned(),
        quote: "USDC".to_owned(),
        size_step: d("0.01"),
        figures: figures(SPOT_DECIMALS, 2),
    }
}

fn draft(kind: OrderKind) -> OrderDraft {
    OrderDraft {
        product: ProductId::new("@107"),
        side: Side::Buy,
        kind,
        approved: Default::default(),
        reduce_only: false,
    }
}

fn limit(price: &str, size: &str, tif: TimeInForce, post_only: bool) -> OrderDraft {
    draft(OrderKind::Limit {
        base_size: d(size),
        price: d(price),
        tif,
        post_only,
    })
}

/// A row as `frontendOpenOrders` writes it (shape read live, values made up), with `changes`.
fn order(changes: &Value) -> OrderDto {
    let mut row = json!({
        "coin": "@107", "side": "A", "limitPx": "63.611", "sz": "0.75", "oid": 645_329_477_169_u64,
        "timestamp": 1_798_573_948_679_i64, "triggerCondition": "N/A", "isTrigger": false,
        "triggerPx": "0.0", "children": [], "isPositionTpsl": false, "reduceOnly": false,
        "orderType": "Limit", "origSz": "1.25", "tif": "Gtc",
        "cloid": "0x0123456789abcdef0123456789abcdef"
    });
    for (name, value) in changes.as_object().unwrap() {
        row[name] = value.clone();
    }
    serde_json::from_value(row).unwrap()
}

#[test]
fn each_market_belongs_to_one_venue_and_an_outcome_to_none() {
    for (coin, spot, perp) in [
        ("@107", true, false),
        ("PURR/USDC", true, false),
        ("BTC", false, true),
        ("xyz:TSLA", false, true),
        ("#10", false, false),
        ("+10", false, false),
        ("", false, false),
    ] {
        assert_eq!(Kind::Spot.owns(coin), spot, "{coin}");
        assert_eq!(Kind::Perp.owns(coin), perp, "{coin}");
    }
    assert_eq!((dex_of("xyz:TSLA"), dex_of("BTC")), ("xyz", ""));
}

#[test]
fn a_spot_pairs_rules_follow_from_its_size_decimals_and_price() {
    let token = |name: &str, decimals| TokenDto {
        name: name.to_owned(),
        index: 0,
        sz_decimals: decimals,
    };
    let pair = PairDto {
        name: "@107".to_owned(),
        tokens: vec![150, 0],
        index: 107,
    };
    let (hype, usdc) = (token("HYPE", 2), token("USDC", 8));
    let spec = |price| spot_spec(&pair, &hype, &usdc, price, 7).unwrap();
    let (rules, listed) = spec(Some(d("63.6115")));
    assert_eq!(listed, listing());
    assert_eq!(rules.id, ProductId::new("@107"));
    assert_eq!(rules.display_name, "HYPE/USDC");
    assert_eq!(rules.base_increment, d("0.01"));
    // The step near the market's price, and the rule for any other.
    assert_eq!(rules.price_increment, d("0.001"));
    assert_eq!(rules.price_step_at(d("9.5")), d("0.0001"));
    assert_eq!(rules.price_step_at(d("0.0001")), d("0.000001"));
    assert_eq!(rules.quote_min, d("10"));
    assert_eq!(rules.fetched_ms, 7);
    // A market nobody trades still has its rules.
    assert_eq!(spec(None).0.price_increment, d("0.000001"));
    // Nine decimals of size leave none for the price: not offered rather than guessed at.
    assert!(spot_spec(&pair, &token("ODD", 9), &usdc, None, 7).is_none());
}

#[test]
fn prices_and_sizes_off_their_step_are_refused_and_never_rounded() {
    let gtc = TimeInForce::GoodTilCancelled;
    let terms = |draft: &OrderDraft| order_terms(draft, &listing(), None, "0x");
    for (price, size) in [("63.611", "1.25"), ("123456", "1"), ("0.000001", "0.01")] {
        let sent = terms(&limit(price, size, gtc, false)).unwrap();
        assert_eq!((sent.price, sent.size), (d(price), d(size)));
    }
    for (price, size) in [
        ("63.6111", "1.25"),
        ("12345.6", "1"),
        ("0.0000015", "100"),
        ("63.611", "1.255"),
        ("0", "1"),
        ("-1", "1"),
        ("1", "0"),
    ] {
        let error = terms(&limit(price, size, gtc, false)).unwrap_err();
        assert_eq!(
            error.kind,
            crate::error::ErrorKind::Invalid,
            "{price} {size}"
        );
        assert!(error.to_string().contains("Nothing was sent"));
    }
}

#[test]
fn an_orders_life_goes_out_as_hyperliquid_names_it_and_what_it_cannot_do_is_refused() {
    let tif = |tif, post_only| {
        order_terms(
            &limit("63.611", "1", tif, post_only),
            &listing(),
            None,
            "0x",
        )
        .map(|t| t.working)
    };
    assert_eq!(
        tif(TimeInForce::GoodTilCancelled, false).unwrap(),
        Working::Limit(Tif::Gtc)
    );
    assert_eq!(
        tif(TimeInForce::GoodTilCancelled, true).unwrap(),
        Working::Limit(Tif::Alo)
    );
    assert_eq!(
        tif(TimeInForce::ImmediateOrCancel, false).unwrap(),
        Working::Limit(Tif::Ioc)
    );
    for (life, post_only) in [
        (TimeInForce::ImmediateOrCancel, true),
        (TimeInForce::FillOrKill, false),
        (TimeInForce::Day, false),
        (TimeInForce::GoodTilDate(1), false),
    ] {
        assert!(tif(life, post_only).is_err(), "{life:?} {post_only}");
    }
    let spend = draft(OrderKind::Market {
        size: OrderSize::Quote(d("25")),
    });
    assert!(order_terms(&spend, &listing(), Some(d("70")), "0x").is_err());
    let stop = draft(OrderKind::StopLimit {
        base_size: d("1"),
        stop_price: d("60"),
        limit_price: d("59"),
        direction: StopDirection::Down,
        tif: TimeInForce::GoodTilCancelled,
    });
    assert!(order_terms(&stop, &listing(), None, "0x").is_err());
}

#[test]
fn a_market_order_is_an_immediate_limit_order_with_a_bound() {
    let market = draft(OrderKind::Market {
        size: OrderSize::Base(d("1.25")),
    });
    let sent = order_terms(&market, &listing(), Some(d("66.791")), "0xid").unwrap();
    assert_eq!(
        (sent.working, sent.price),
        (Working::Limit(Tif::Ioc), d("66.791"))
    );
    assert_eq!((sent.asset, sent.cloid.as_str()), (10_107, "0xid"));
    // Nothing to trade against: there is no price to send.
    assert!(order_terms(&market, &listing(), None, "0xid").is_err());
}

#[test]
fn a_bound_is_on_the_step_and_never_past_five_percent_of_the_middle() {
    let fine = figures(SPOT_DECIMALS, 2);
    for (middle, buy, sell) in [
        ("63.6105", "66.791", "60.43"),
        ("90004.5", "94504", "85505"),
        // A buy's bound has one digit more before the point, and so a coarser step.
        ("9.9999", "10.499", "9.5"),
        ("0.000003", "0.000003", "0.000003"),
    ] {
        let middle = d(middle);
        let up = market_bound(Side::Buy, middle, &fine).unwrap();
        let down = market_bound(Side::Sell, middle, &fine).unwrap();
        assert_eq!((up, down), (d(buy), d(sell)), "{middle}");
        assert!(up <= middle * d("1.05") && down >= middle * d("0.95"));
        for bound in [up, down] {
            assert!(is_multiple(bound, fine.step_at(bound)), "{bound}");
        }
    }
    assert_eq!(market_bound(Side::Buy, Decimal::MAX, &fine), None);
}

#[test]
fn our_client_id_survives_the_trip_and_another_is_not_sent() {
    let ours = "3f2b8c1a-9d4e-4f60-8a7b-0c1d2e3f4a5b";
    let wire = wire_client_id(ours).unwrap();
    assert_eq!(wire, "0x3f2b8c1a9d4e4f608a7b0c1d2e3f4a5b");
    assert_eq!(own_client_id(&wire), ClientOrderId::new(ours));
    for bad in [
        "",
        "mine",
        "3f2b8c1a",
        "zf2b8c1a-9d4e-4f60-8a7b-0c1d2e3f4a5b",
    ] {
        assert_eq!(wire_client_id(bad), None, "{bad}");
    }
    // Whatever another program put there is shown as it is.
    assert_eq!(own_client_id("0xéé"), ClientOrderId::new("0xéé"));
}

#[test]
fn an_open_order_is_read_with_its_progress() {
    let read = live_order(&order(&json!({})), "open", 9).unwrap();
    assert_eq!(read.id, OrderId::new("645329477169"));
    assert_eq!(
        read.client_id,
        Some(ClientOrderId::new("01234567-89ab-cdef-0123-456789abcdef"))
    );
    assert_eq!((read.side, read.order_type), (Side::Sell, OrderType::Limit));
    assert_eq!(read.status, OrderStatus::Open);
    assert_eq!(read.size, Some(OrderSize::Base(d("1.25"))));
    assert_eq!(read.filled_size, d("0.5"));
    assert_eq!(read.limit_price, Some(d("63.611")));
    assert_eq!((read.stop_price, read.stop_direction), (None, None));
    assert_eq!(read.tif, Some(TimeInForce::GoodTilCancelled));
    assert_eq!(read.updated_ms, Some(9));
    // Its price is in its trades, not here.
    assert_eq!(read.average_price, None);
    let post_only = live_order(&order(&json!({"tif": "Alo"})), "open", 9).unwrap();
    assert!(post_only.post_only && !read.post_only);
}

#[test]
fn a_stop_and_a_take_profit_are_shown_as_what_they_are() {
    for (kind, condition, order_type, direction, has_limit) in [
        (
            "Stop Market",
            "Price below 60",
            OrderType::StopMarket,
            StopDirection::Down,
            false,
        ),
        (
            "Stop Limit",
            "Price above 70",
            OrderType::StopLimit,
            StopDirection::Up,
            true,
        ),
        (
            "Take Profit Market",
            "Price above 70",
            OrderType::TakeProfitMarket,
            StopDirection::Up,
            false,
        ),
        (
            "Take Profit Limit",
            "Price below 60",
            OrderType::TakeProfit,
            StopDirection::Down,
            true,
        ),
    ] {
        // One that closes a whole position has no size (`origSz` 0) and no time in force.
        let row = order(
            &json!({"orderType": kind, "isTrigger": true, "triggerPx": "65",
            "triggerCondition": condition, "origSz": "0.0", "sz": "0.0", "tif": null}),
        );
        let read = live_order(&row, "open", 1).unwrap();
        assert_eq!(read.order_type, order_type);
        assert_eq!(read.stop_price, Some(d("65")));
        assert_eq!(read.stop_direction, Some(direction));
        assert_eq!(read.limit_price.is_some(), has_limit, "{kind}");
        assert_eq!((read.size, read.tif), (None, None));
        assert_eq!(read.filled_size, Decimal::ZERO);
    }
    let odd = live_order(&order(&json!({"orderType": "Something New"})), "open", 1).unwrap();
    assert_eq!(odd.order_type, OrderType::Other);
}

#[test]
fn every_state_ends_an_order_the_way_it_says() {
    for (state, status, has_reason) in [
        ("open", OrderStatus::Open, false),
        ("triggered", OrderStatus::Open, false),
        ("filled", OrderStatus::Filled, false),
        ("canceled", OrderStatus::Cancelled, false),
        ("selfTradeCanceled", OrderStatus::Cancelled, true),
        ("scheduledCancel", OrderStatus::Cancelled, true),
        ("somethingNewCanceled", OrderStatus::Cancelled, true),
        ("rejected", OrderStatus::Failed, true),
        ("badAloPxRejected", OrderStatus::Failed, true),
        ("iocCancelRejected", OrderStatus::Failed, true),
        ("insufficientSpotBalanceRejected", OrderStatus::Failed, true),
        ("somethingNewRejected", OrderStatus::Failed, true),
        // Never heard of: it may still trade.
        ("paused", OrderStatus::Unknown, false),
    ] {
        let left = if state == "filled" { "0.0" } else { "0.75" };
        let read = live_order(&order(&json!({"sz": left})), state, 1).unwrap();
        assert_eq!(read.status, status, "{state}");
        assert_eq!(read.reason.is_some(), has_reason, "{state}");
        assert_eq!(read.stop_triggered, state == "triggered");
    }
    let filled = live_order(&order(&json!({"sz": "0.0"})), "filled", 1).unwrap();
    assert_eq!(filled.filled_size, d("1.25"));
    // A cancelled one keeps what had filled.
    let cancelled = live_order(&order(&json!({})), "canceled", 1).unwrap();
    assert_eq!(cancelled.filled_size, d("0.5"));
}

/// "filled" means done: this market order for 0.18813 found 0.03066 (read live).
#[test]
fn an_order_that_is_filled_in_part_is_not_called_filled() {
    let state: OrderStateDto =
        serde_json::from_str(include_str!("fixtures/order_filled_in_part.json")).unwrap();
    let read = live_order(&state.order, &state.status, state.status_timestamp).unwrap();
    assert_eq!(read.filled_size, d("0.03066"));
    assert_eq!(read.size, Some(OrderSize::Base(d("0.18813"))));
    assert_eq!(read.status, OrderStatus::Cancelled);
    assert!(read.reason.unwrap().contains("Only part"));
}

/// A reduce only order shrinks with its position: what is left of it says nothing about trades.
#[test]
fn an_ending_that_lowers_the_size_by_itself_shows_no_fill_that_never_happened() {
    for state in [
        "reduceOnlyCanceled",
        "marginCanceled",
        "somethingNewCanceled",
    ] {
        let read = live_order(&order(&json!({"sz": "0.1"})), state, 1).unwrap();
        assert_eq!(read.status, OrderStatus::Cancelled, "{state}");
        assert_eq!(read.filled_size, Decimal::ZERO, "{state}");
    }
}

#[test]
fn a_row_without_what_makes_it_an_order_is_not_one() {
    assert!(live_order(&order(&json!({"side": "X"})), "open", 1).is_none());
    let bare = json!({"coin": "@107", "side": "B", "oid": 1, "timestamp": 1, "origSz": "1"});
    assert!(serde_json::from_value::<OrderDto>(bare).is_err());
}

fn fill(fee: &str, token: &str) -> FillDto {
    serde_json::from_value(json!({
        "coin": "@107", "px": "64.969", "sz": "0.16", "side": "B", "time": 1_798_574_183_017_i64,
        "startPosition": "3.2", "dir": "Buy", "closedPnl": "0.0", "hash": "0x00", "oid": 645,
        "crossed": true, "fee": fee, "tid": 620_065_034_053_301_u64, "feeToken": token,
        "twapId": null
    }))
    .unwrap()
}

fn us() -> Address {
    Address::parse("0x00000000000000000000000000000000000000aa").unwrap()
}

/// Whoever trades with a liquidated account is told of the liquidation too.
#[test]
fn a_liquidation_is_the_accounts_own_only_when_it_names_the_account() {
    let mut row = fill("0.1", "USDC");
    let cause = |row: &FillDto| live_fill(row, &us(), None, None).unwrap().cause;
    assert_eq!(cause(&row), FillCause::Order);
    let liquidation = |user: &str| {
        serde_json::from_value(json!({"liquidatedUser": user, "markPx": "60", "method": "market"}))
            .unwrap()
    };
    row.liquidation = Some(liquidation("0x00000000000000000000000000000000000000AA"));
    assert_eq!(cause(&row), FillCause::Liquidation);
    row.liquidation = Some(liquidation("0x00000000000000000000000000000000000000bb"));
    assert_eq!(cause(&row), FillCause::Order);
    row.liquidation = None;
    row.dir = "Auto-Deleveraging".to_owned();
    assert_eq!(cause(&row), FillCause::AutoDeleveraging);
}

/// The rule of the reference's page on asset ids: `BTC` is 0, and the first market of the second
/// exchange in the list (the first being Hyperliquid's own) is 110000.
#[test]
fn a_perpetual_is_numbered_by_its_place_and_its_exchanges() {
    assert_eq!(perp_asset(0, 0), Some(0));
    assert_eq!(perp_asset(0, 159), Some(159));
    assert_eq!(perp_asset(1, 0), Some(110_000));
    assert_eq!(perp_asset(3, 27), Some(130_027));
    // A place past the next exchange's first number would name that exchange's market.
    assert_eq!(perp_asset(1, 10_000), None);
    assert_eq!(perp_asset(0, 10_000), None);
}

#[test]
fn a_stop_loss_becomes_a_market_order_that_waits_and_only_reduces() {
    let listing = Listing {
        asset: 0,
        base: "BTC".to_owned(),
        quote: "USDC".to_owned(),
        size_step: d("0.00001"),
        figures: figures(PERP_DECIMALS, 5),
    };
    let draft = |side, price: &str, role, reduce_only| OrderDraft {
        product: ProductId::new("BTC"),
        side,
        kind: OrderKind::Trigger {
            base_size: d("0.5"),
            trigger_price: d(price),
            role,
        },
        reduce_only,
        approved: Default::default(),
    };
    let terms = |draft: &OrderDraft| order_terms(draft, &listing, None, "0x00");
    // Both close a long with a sell, which may trade 10% below its trigger.
    for role in [TriggerRole::StopLoss, TriggerRole::TakeProfit] {
        let made = terms(&draft(Side::Sell, "85000", role, true)).unwrap();
        assert_eq!((made.price, made.reduce_only), (d("76500"), true));
        assert_eq!(
            made.working,
            Working::Trigger {
                price: d("85000"),
                role
            }
        );
    }
    let short = terms(&draft(Side::Buy, "85001", TriggerRole::StopLoss, true)).unwrap();
    assert_eq!(short.price, d("93501"), "10% above, on the step");
    // One that could open a position is never made, and a trigger off the step is not rounded.
    let opens = draft(Side::Sell, "85000", TriggerRole::StopLoss, false);
    assert_eq!(terms(&opens).unwrap_err().kind, ErrorKind::Unsupported);
    let off = draft(Side::Sell, "85000.5", TriggerRole::StopLoss, true);
    assert_eq!(terms(&off).unwrap_err().kind, ErrorKind::Invalid);
}

#[test]
fn a_fee_is_told_in_the_quote_asset_when_it_can_be() {
    let fee = |amount: &str, token: &str| {
        live_fill(&fill(amount, token), &us(), Some("HYPE"), Some("USDC"))
            .unwrap()
            .fee
    };
    assert_eq!(fee("0.0073", "USDC"), d("0.0073"));
    // A buyer pays in the asset bought: that much of it, at the price of the trade.
    assert_eq!(fee("0.0001", "HYPE"), d("0.0064969"));
    // A rebate is money back.
    assert_eq!(fee("-0.02", "USDC"), d("-0.02"));
    // One reference example writes the token with a space before it.
    assert_eq!(fee("0.01", " USDC"), d("0.01"));
    assert_eq!(fee("5", "PURR"), Decimal::ZERO);
    // The market is not known: no fee is guessed.
    assert_eq!(
        live_fill(&fill("1", "USDC"), &us(), None, None)
            .unwrap()
            .fee,
        Decimal::ZERO
    );
}

#[test]
fn a_trade_is_known_by_more_than_its_number() {
    let one = live_fill(&fill("0", "USDC"), &us(), None, None).unwrap();
    assert_eq!(one.id, "1798574183017:@107:620065034053301:645");
    assert_eq!(one.liquidity, Some(Liquidity::Taker));
    assert_eq!(one.order_id, OrderId::new("645"));
    let mut dust = fill("0", "USDC");
    dust.tid = 0;
    let mut other = dust.clone();
    other.oid = 646;
    let id = |dto: &FillDto| live_fill(dto, &us(), None, None).unwrap().id;
    assert_ne!(id(&dust), id(&other));
}

/// A position as `clearinghouseState` writes it (shape read live, values made up).
fn position(changes: &Value) -> PositionDto {
    let mut row = json!({
        "coin": "xyz:TSLA", "szi": "-1.5",
        "leverage": {"type": "isolated", "value": 18, "rawUsd": "600.02"},
        "entryPx": "390.5", "positionValue": "582.9", "unrealizedPnl": "2.85",
        "returnOnEquity": "0.09", "liquidationPx": "405.52755", "marginUsed": "31.4",
        "maxLeverage": 20, "cumFunding": {"allTime": "0.1", "sinceOpen": "0", "sinceChange": "0"}
    });
    for (name, value) in changes.as_object().unwrap() {
        row[name] = value.clone();
    }
    serde_json::from_value(row).unwrap()
}

#[test]
fn a_position_is_read_with_its_side_and_only_with_what_is_stated() {
    let account = AccountId::new("0xaa");
    let read = |changes: &Value| position_from(&position(changes), &account, "USDC", Some(3));
    let short = read(&json!({})).unwrap().unwrap();
    assert_eq!((short.side, short.size), (PositionSide::Short, d("1.5")));
    assert_eq!(short.entry_price, d("390.5"));
    assert_eq!(short.mark_price, Some(d("388.6")));
    assert_eq!(short.liquidation_price, Some(d("405.52755")));
    assert_eq!(short.leverage, Some(d("18")));
    assert_eq!(short.margin_mode, Some(MarginMode::Isolated));
    assert_eq!(short.margin, Some(d("31.4")));
    assert_eq!((short.realized_pnl, short.closable_size), (None, None));

    let long = read(
        &json!({"szi": "1.5", "liquidationPx": null, "positionValue": "1000",
        "leverage": {"type": "cross", "value": 5}}),
    )
    .unwrap()
    .unwrap();
    assert_eq!(long.side, PositionSide::Long);
    assert_eq!(long.margin_mode, Some(MarginMode::Cross));
    assert_eq!(long.liquidation_price, None, "not stated, so not known");
    // 1000 / 1.5, on the three decimals a price of this market may have.
    assert_eq!(long.mark_price, Some(d("666.667")));

    assert_eq!(read(&json!({"szi": "0.0"})), Ok(None));
    // A position that cannot be shown is an error, not "no position".
    assert_eq!(read(&json!({"entryPx": null})), Err(Unreadable));
}

#[test]
fn a_perpetuals_rules_have_two_decimals_less_than_a_spot_markets() {
    let dto: PerpDto = serde_json::from_value(
        json!({"name": "xyz:TSLA", "szDecimals": 3, "maxLeverage": 20, "isDelisted": true}),
    )
    .unwrap();
    let spec = perp_spec(&dto, "USDC", 1).unwrap();
    assert_eq!((spec.base.as_str(), spec.quote.as_str()), ("TSLA", "USDC"));
    assert_eq!(spec.price_increment, d("0.001"));
    assert_eq!(spec.price_step_at(d("388.61")), d("0.01"));
    assert!(spec.restrictions.blocked_reason().is_some());

    // A mark price has more digits than an order's price may have, and keeps them when written in the
    // market's increment.
    let btc = json!({"name": "BTC", "szDecimals": 5, "maxLeverage": 40});
    let spec = perp_spec(&serde_json::from_value(btc).unwrap(), "USDC", 1).unwrap();
    assert_eq!(spec.price_increment, d("0.1"));
    assert!(is_multiple(d("48673.2"), spec.price_increment));
    assert_eq!(spec.price_step_at(d("48673")), d("1"));
}

/// Hyperliquid says of every listed order whether it may only reduce, a stop of the user's own
/// making included. The stream does not.
#[test]
fn an_order_says_whether_it_may_only_reduce_where_there_are_positions() {
    let acts_on = |changes: Value| {
        live_order(&order(&changes), "open", 1)
            .expect("an order")
            .acts_on
    };
    for reduce_only in [true, false] {
        assert_eq!(
            acts_on(json!({"coin": "BTC", "reduceOnly": reduce_only})),
            ActsOn::Market { reduce_only }
        );
    }
    let unsaid = json!({"coin": "BTC", "reduceOnly": null});
    assert_eq!(acts_on(unsaid), ActsOn::NotStated);
    assert_eq!(acts_on(json!({"coin": "@107"})), ActsOn::NotStated);
}
