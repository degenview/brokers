//! Public answers read from `https://api.hyperliquid.xyz/info` on 2026-12-29, cut to a few rows and
//! otherwise as they came. No key is needed for any of them, and none holds a person's account.

use serde::de::DeserializeOwned;

use super::mapping::{perp_spec, spot_spec};
use super::wire::{BookDto, FeesDto, OrderStatusDto, PerpMetaDto, SpotContextDto, SpotMetaDto};
use rust_decimal::Decimal;

fn read<T: DeserializeOwned>(text: &str) -> T {
    serde_json::from_str(text).expect("the live shape")
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

#[test]
fn the_list_of_spot_markets() {
    let (meta, contexts): (SpotMetaDto, Vec<SpotContextDto>) =
        read(include_str!("fixtures/spot_meta_and_contexts.json"));
    let token = |index| meta.tokens.iter().find(|t| t.index == index).unwrap();
    let spec = |name: &str| {
        let pair = meta.universe.iter().find(|p| p.name == name).unwrap();
        let price = contexts.iter().find(|c| c.coin == name).unwrap();
        spot_spec(
            pair,
            token(pair.tokens[0]),
            token(pair.tokens[1]),
            price.mid_px.or(price.mark_px),
            1,
        )
        .unwrap()
    };
    // The reference: HYPE is the pair 107, and PURR/USDC is sent as 10000.
    let (hype, listing) = spec("@107");
    assert_eq!(hype.display_name, "HYPE/USDC");
    assert_eq!((listing.asset, hype.base_increment), (10_107, d("0.01")));
    assert_eq!(hype.price_increment, d("0.001"));
    let (purr, listing) = spec("PURR/USDC");
    assert_eq!((listing.asset, purr.base_increment), (10_000, d("1")));
    assert_eq!(purr.price_increment, d("0.000001"));
    let (btc, _) = spec("@142");
    assert_eq!((btc.base.as_str(), btc.price_increment), ("UBTC", d("1")));
}

/// Every price on the live book is one the rules allow.
#[test]
fn the_book_keeps_to_the_price_rule() {
    let book: BookDto = read(include_str!("fixtures/l2_book.json"));
    assert_eq!(book.levels.len(), 2);
    let figures = crate::model::types::PriceFigures {
        digits: 5,
        finest: d("0.000001"),
    };
    for level in book.levels.iter().flatten() {
        let step = figures.step_at(level.px);
        assert!((level.px % step).is_zero(), "{} {step}", level.px);
    }
    assert!(book.levels[0][0].px < book.levels[1][0].px);
}

#[test]
fn the_list_of_perpetuals_exchanges() {
    let metas: Vec<PerpMetaDto> = read(include_str!("fixtures/all_perp_metas.json"));
    assert_eq!(metas[0].universe[0].name, "BTC");
    assert_eq!(super::mapping::dex_of(&metas[1].universe[1].name), "xyz");
    assert_eq!(metas[2].collateral_token, 360);
    let spec = perp_spec(&metas[2].universe[0], "USDH", 1).unwrap();
    assert!(spec.restrictions.trading_disabled, "delisted");
}

#[test]
fn an_accounts_fee_rates() {
    let fees: FeesDto = read(include_str!("fixtures/user_fees.json"));
    assert_eq!(fees.user_spot_cross_rate, Some(d("0.0007")));
    assert!(fees.user_spot_add_rate.is_some() && fees.user_add_rate.is_some());
}

#[test]
fn an_order_that_is_not_there() {
    let answer: OrderStatusDto = read(r#"{"status":"unknownOid"}"#);
    assert!(answer.order.is_none());
}
