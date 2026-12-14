//! The adapter's readers against the example answers in Kraken's published OpenAPI document
//! (`testdata/published_examples.json`: the `result` of each endpoint's example, copied from
//! <https://docs.kraken.com/openapi/spot-rest.yaml> on 2026-12-14). They are Kraken's own
//! examples, not the fake's: a shape the fake never produces may still be one Kraken sends. The
//! examples are documentation, so their figures are not always consistent with each other (a
//! `stop-loss-limit` order whose `price2` is `0`); only what the readers must survive is asserted.

use super::connection::decode;
use super::mapping::{fill_from, order_from};
use super::wire::{
    AddOrderResult, ApiKeyInfo, BalanceExDto, ClosedOrdersResult, OpenOrdersResult, OrderDto,
    TradeVolumeDto, TradesHistoryResult, WsToken,
};
use crate::model::types::{LiveOrder, OrderStatus, ProductId};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::BTreeMap;

/// REST answers are read as sent (only the WebSocket's numbers are quoted first).
fn examples() -> Value {
    serde_json::from_str(include_str!("testdata/published_examples.json")).unwrap()
}

fn market(_: &str) -> ProductId {
    ProductId::new("BTC/USD")
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn order(id: &str, dto: &OrderDto) -> LiveOrder {
    order_from(id, dto, &market).unwrap_or_else(|| panic!("{id} should be read"))
}

#[test]
fn the_key_info_example_is_read_with_its_permissions_and_account() {
    let info: ApiKeyInfo = decode(examples()["GetApiKeyInfo"].clone(), "key").unwrap();
    assert_eq!(
        info.permissions,
        [
            "query-funds",
            "withdraw-funds",
            "query-open-trades",
            "modify-trades"
        ]
    );
    assert!(
        !info.iban.is_empty(),
        "the account id the journal is scoped to"
    );
    assert_eq!(info.valid_until, "0");
    assert_eq!(info.signing_alg, "v_1");
}

#[test]
fn the_extended_balance_example_is_read_even_though_it_writes_numbers() {
    // The document's example shows amounts as JSON numbers where its schema says text; both are read.
    let balances: BTreeMap<String, BalanceExDto> =
        decode(examples()["BalanceEx"].clone(), "balances").unwrap();
    assert_eq!(balances["XXBT"].balance, "1.2435");
    assert_eq!(balances["XXBT"].hold_trade, "0.8423");
    assert_eq!(balances["ZUSD"].balance, "25435.21");
}

#[test]
fn open_orders_keep_what_is_filled_and_the_average_price() {
    let open: OpenOrdersResult = decode(examples()["OpenOrders"].clone(), "open").unwrap();
    assert_eq!(open.open.len(), 2);
    let part = order("OQCLML-BW3P3-BUCMWZ", &open.open["OQCLML-BW3P3-BUCMWZ"]);
    assert_eq!(part.status, OrderStatus::Open);
    assert_eq!(part.filled_size, d("0.375"));
    assert_eq!(part.limit_price, Some(d("30010")));
    assert_eq!(part.average_price, Some(d("30010")));
    let untouched = order("OB5VMB-B4U2U-DK2WRW", &open.open["OB5VMB-B4U2U-DK2WRW"]);
    assert_eq!(untouched.filled_size, Decimal::ZERO);
    assert_eq!(untouched.average_price, None);
}

#[test]
fn closed_and_queried_orders_are_finished_in_the_right_way() {
    let closed: ClosedOrdersResult = decode(examples()["ClosedOrders"].clone(), "closed").unwrap();
    assert!(closed.closed.values().all(|dto| dto.status == "canceled"));
    for (id, dto) in &closed.closed {
        assert_eq!(order(id, dto).status, OrderStatus::Cancelled, "{id}");
    }
    let queried: BTreeMap<String, OrderDto> =
        decode(examples()["QueryOrders"].clone(), "query").unwrap();
    for (id, dto) in &queried {
        let read = order(id, dto);
        assert_eq!(read.status, OrderStatus::Filled, "{id}");
        assert_eq!(
            read.filled_size,
            read.size.map_or(Decimal::ZERO, |s| s.amount())
        );
    }
}

#[test]
fn trades_become_fills_with_the_liquidity_they_report() {
    let history: TradesHistoryResult =
        decode(examples()["TradesHistory"].clone(), "trades").unwrap();
    assert_eq!(history.trades.len(), 2);
    for (id, dto) in &history.trades {
        let fill = fill_from(id, dto, &market).unwrap_or_else(|| panic!("{id}"));
        assert_eq!(fill.order_id.as_str(), "OQCLML-BW3P3-BUCMWZ");
        assert_eq!(fill.price, d("30010"));
        assert!(fill.time_ms > 1_688_000_000_000);
    }
}

#[test]
fn the_fee_schedule_and_the_token_and_the_new_order_examples_are_read() {
    let ex = examples();
    let volume: TradeVolumeDto = decode(ex["TradeVolume"].clone(), "volume").unwrap();
    assert_eq!(volume.currency, "ZUSD");
    assert_eq!(volume.fees.as_ref().unwrap()["XXBTZUSD"].fee, "0.1000");
    assert_eq!(
        volume.fees_maker.as_ref().unwrap()["XXBTZUSD"].fee,
        "0.0000"
    );
    let token: WsToken = decode(ex["GetWebSocketsToken"].clone(), "token").unwrap();
    assert!(!token.token.is_empty());
    assert_eq!(token.expires, 900);
    for (name, body) in ex["AddOrder"].as_object().unwrap() {
        let placed: AddOrderResult = decode(body.clone(), "placed").unwrap();
        assert!(!placed.txid.is_empty(), "{name}");
    }
}

/// Every figure of an order and of a trade, one at a time, replaced by the values that break
/// arithmetic (the largest `Decimal`, a tiny one, a negative, an exponent, `NaN`, text, nothing, a
/// number where text is expected). Reading must not panic, and an order or fill that is read must
/// have sane figures: no negative size, no fill larger than the largest `Decimal` allows to sum.
#[test]
fn extreme_figures_never_panic_the_readers() {
    const EXTREMES: [&str; 9] = [
        "79228162514264337593543950335",
        "0.0000000000000000000000000001",
        "-1",
        "-0.00000001",
        "1e400",
        "NaN",
        "",
        "not a number",
        "0",
    ];
    fn each_leaf(value: &Value, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    path.push(key.clone());
                    each_leaf(child, path, out);
                    path.pop();
                }
            }
            Value::String(_) | Value::Number(_) => out.push(path.clone()),
            _ => {}
        }
    }
    fn set(value: &mut Value, path: &[String], to: Value) {
        let mut at = value;
        for key in path {
            at = &mut at[key.as_str()];
        }
        *at = to;
    }
    let ex = examples();
    let mut checked = 0_u32;
    for (group, name) in [("OpenOrders", "open"), ("ClosedOrders", "closed")] {
        for (id, body) in ex[group][name].as_object().unwrap() {
            let mut leaves = Vec::new();
            each_leaf(body, &mut Vec::new(), &mut leaves);
            for leaf in leaves {
                for extreme in EXTREMES {
                    for replacement in [Value::String(extreme.to_owned()), Value::Bool(true)] {
                        let mut changed = body.clone();
                        set(&mut changed, &leaf, replacement);
                        if let Ok(dto) = serde_json::from_value::<OrderDto>(changed)
                            && let Some(read) = order_from(id, &dto, &market)
                        {
                            assert!(read.filled_size >= Decimal::ZERO, "{id} {leaf:?} {extreme}");
                            assert!(read.fees >= Decimal::ZERO, "{id} {leaf:?} {extreme}");
                        }
                        checked += 1;
                    }
                }
            }
        }
    }
    for (id, body) in ex["TradesHistory"]["trades"].as_object().unwrap() {
        let mut leaves = Vec::new();
        each_leaf(body, &mut Vec::new(), &mut leaves);
        for leaf in leaves {
            for extreme in EXTREMES {
                let mut changed = body.clone();
                set(&mut changed, &leaf, Value::String(extreme.to_owned()));
                if let Ok(dto) = serde_json::from_value::<super::wire::TradeDto>(changed)
                    && let Some(fill) = fill_from(id, &dto, &market)
                {
                    assert!(fill.size > Decimal::ZERO, "{id} {leaf:?} {extreme}");
                    assert!(fill.price >= Decimal::ZERO, "{id} {leaf:?} {extreme}");
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 1_000, "{checked}");
}

/// The same for what is added up: balances at the largest `Decimal` must be skipped, not panic.
#[test]
fn balances_too_large_to_add_are_not_read() {
    use super::mapping::spendable;
    let max = d("79228162514264337593543950335");
    assert_eq!(spendable(d("10"), d("0"), d("0"), d("3")), Some(d("7")));
    assert_eq!(
        spendable(d("1"), d("0"), d("0"), d("3")),
        Some(Decimal::ZERO),
        "never below zero"
    );
    assert_eq!(
        spendable(d("10"), d("5"), d("2"), d("3")),
        Some(d("10")),
        "credit counts"
    );
    assert_eq!(spendable(max, max, d("0"), d("0")), None);
    assert_eq!(spendable(-max, d("0"), max, d("0")), None);
    assert_eq!(spendable(max, d("0"), d("0"), -max), None);
}

/// And the rules of a market: every figure of the real `XXBTZUSD` entry, one at a time.
#[test]
fn extreme_market_rules_never_panic_the_reader() {
    use super::mapping::spec_from;
    use super::wire::AssetPairDto;
    let real: Value = serde_json::json!({
        "altname": "XBTUSD", "wsname": "XBT/USD", "aclass_base": "currency", "base": "XXBT",
        "aclass_quote": "currency", "quote": "ZUSD", "cost_decimals": 5, "pair_decimals": 1,
        "lot_decimals": 8, "ordermin": "0.00006", "costmin": "0.5", "tick_size": "0.1",
        "status": "online", "execution_venue": "international"
    });
    let mut seen = 0_u32;
    for key in real.as_object().unwrap().keys() {
        for extreme in [
            serde_json::json!("79228162514264337593543950335"),
            serde_json::json!("0.0000000000000000000000000001"),
            serde_json::json!("-1"),
            serde_json::json!("1e400"),
            serde_json::json!("NaN"),
            serde_json::json!(""),
            serde_json::json!(4_294_967_295_u64),
            serde_json::json!(19),
            serde_json::json!(-1),
            serde_json::json!(null),
            serde_json::json!(true),
        ] {
            let mut changed = real.clone();
            changed[key.as_str()] = extreme;
            if let Ok(dto) = serde_json::from_value::<AssetPairDto>(changed)
                && let Some((spec, _)) = spec_from("K", &dto, 0)
            {
                assert!(spec.price_increment > Decimal::ZERO, "{key}");
                assert!(spec.base_increment > Decimal::ZERO, "{key}");
                assert!(
                    spec.base_min >= Decimal::ZERO && spec.quote_min >= Decimal::ZERO,
                    "{key}"
                );
            }
            seen += 1;
        }
    }
    assert!(seen > 100);
}

/// Shapes other clients recorded from the real REST API in 2025 and 2026 (written out by hand
/// here, not copied): `reason` and `refid` as `null`, `aclass` in `descr` and in trades, no
/// `time_in_force` on a market order, an order with a client id and a `null` `userref`, orders that
/// trigger (`price` is the trigger and `price2` the limit), trailing stops whose prices are
/// percentages, and a balance list with earning and tokenized variants.
#[test]
fn shapes_recorded_from_the_real_service_are_read() {
    use super::mapping::balance_asset;
    use super::wire::TradeDto;
    use serde_json::json;
    let order = |body: Value| -> Option<LiveOrder> {
        let dto: OrderDto = serde_json::from_value(body).unwrap();
        order_from("O1", &dto, &market)
    };
    let sold = order(json!({"refid": null, "userref": 0, "status": "closed", "reason": null,
        "opentm": 1793816615.750875, "closetm": 1793816615.750875, "starttm": 0, "expiretm": 0,
        "descr": {"pair": "USDCUSD", "aclass": "forex", "type": "sell", "ordertype": "market",
            "price": "0", "price2": "0", "leverage": "none", "order": "sell 10.00000000 USDCUSD @ market",
            "close": ""},
        "vol": "10.00000000", "vol_exec": "10.00000000", "cost": "9.99800000", "fee": "0.01999600",
        "price": "0.9998", "stopprice": "0.00000000", "limitprice": "0.00000000", "misc": "",
        "oflags": "fciq", "trades": ["TXH2XG-5QPJ4-23ORQK"]}))
    .unwrap();
    assert_eq!(sold.status, OrderStatus::Filled);
    assert_eq!(sold.filled_size, d("10"));
    assert_eq!(sold.average_price, Some(d("0.9998")));
    assert_eq!(sold.fees, d("0.019996"));
    assert_eq!(sold.tif, None, "a market order has no time in force");

    let with_id = order(
        json!({"userref": null, "cl_ord_id": "123", "status": "open",
        "opentm": 1705259439.563, "descr": {"pair": "ETHUSDT", "aclass": "forex", "type": "buy",
            "ordertype": "limit", "price": "50.00000", "price2": "0"},
        "vol": "0.20000000", "vol_exec": "0.00000000", "cost": "0.00000", "fee": "0.00000",
        "price": "0.00000", "oflags": "fciq"}),
    )
    .unwrap();
    assert_eq!(with_id.client_id.as_ref().map(|c| c.as_str()), Some("123"));

    let stop = order(json!({"status": "open", "opentm": 1793816615.0, "misc": "",
        "descr": {"pair": "USDCEUR", "type": "buy", "ordertype": "stop-loss-limit",
            "price": "1.3403", "price2": "1.3500", "order": "buy 5.00000000 USDCEUR @ stop loss 1.3403 -> limit 1.3500"},
        "vol": "5.00000000", "vol_exec": "0.00000000", "cost": "0.00000000", "fee": "0.00000000",
        "price": "0.00000000", "stopprice": "0.00000000", "limitprice": "0.00000000"}))
    .unwrap();
    assert_eq!(stop.stop_price, Some(d("1.3403")), "the trigger is `price`");
    assert_eq!(stop.limit_price, Some(d("1.35")), "the limit is `price2`");

    let trailing = order(json!({"status": "open", "opentm": 1793816615.0,
        "descr": {"pair": "USDCEUR", "type": "buy", "ordertype": "trailing-stop-limit",
            "price": "+50.0000%", "price2": "+1.0000%"},
        "vol": "5.00000000", "vol_exec": "0.00000000", "cost": "0.00000000", "fee": "0.00000000",
        "price": "0.00000000", "stopprice": "1.34020000", "limitprice": "0.89350000"}))
    .unwrap();
    assert_eq!(trailing.limit_price, None, "a percentage is not a price");
    assert_eq!(trailing.stop_price, None);

    let trade: TradeDto = serde_json::from_value(json!({"ordertxid": "OX6CYI-EUPXR-OWAK3C",
        "postxid": "TKH2SE-M7IF5-CFI7LT", "pair": "USDCUSD", "aclass": "forex", "time": 1793816615.750875,
        "type": "sell", "ordertype": "market", "tradeordertype": "market", "price": "0.99980000",
        "cost": "9.99800000", "fee": "0.01999600", "vol": "10.00000000", "margin": "0.00000000",
        "leverage": "0", "misc": "", "trade_id": 24023521, "maker": false}))
    .unwrap();
    let fill = fill_from("TXH2XG-5QPJ4-23ORQK", &trade, &market).unwrap();
    assert_eq!(
        (fill.price, fill.size, fill.fee),
        (d("0.9998"), d("10"), d("0.019996"))
    );

    for (key, spendable) in [
        ("USDT", Some("USDT")),
        ("XXBT", Some("BTC")),
        ("XETH", Some("ETH")),
        ("USDT.M", None),
        ("AMBRx.T", None),
        ("ETH.F", None),
        ("DOT.S", None),
    ] {
        assert_eq!(balance_asset(key).as_deref(), spendable, "{key}");
    }
}
