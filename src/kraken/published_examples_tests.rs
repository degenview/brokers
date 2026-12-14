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
